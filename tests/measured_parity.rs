//! Behaviour read off Obsidian 1.16.2, end to end.
//!
//! Every expected value is a CLI answer or a rule in the shipped bundle;
//! `docs/divergences.md` has the tables.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use bases_mcp::base::{BaseFile, Direction, FilterNode, QueryOptions, QueryResult, parse_base};
use bases_mcp::evaluator::{EvalContext, evaluate_expression};
use bases_mcp::render::markdown::{RenderStyle, render_markdown};
use bases_mcp::service::{NoteOptions, Resolver};
use bases_mcp::stdlib::parse_date_loose;
use bases_mcp::value::BasesValue;
use bases_mcp::vault::{FsVaultSource, Vault};
use common::futures_block_on as run;
use tempfile::TempDir;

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

fn query_files(files: &[(&str, &str)]) -> QueryResult {
    let (_dir, resolver) = vault(files);
    run(resolver.query("T.base", &QueryOptions::default())).expect("the base resolves")
}

fn names(result: &QueryResult) -> Vec<&str> {
    result.rows.iter().map(|row| row.path.as_str()).collect()
}

fn group_keys(result: &QueryResult) -> Vec<&str> {
    result
        .groups
        .as_ref()
        .expect("grouped")
        .iter()
        .map(|group| group.key.as_str())
        .collect()
}

fn displays(values: &[BasesValue]) -> Vec<String> {
    values.iter().map(BasesValue::to_display_string).collect()
}

fn parse_error(yaml: &str) -> String {
    parse_base("T.base", yaml)
        .expect_err("the base is refused")
        .message()
        .to_string()
}

#[test]
fn a_base_with_no_views_gets_one_default_table_view() {
    for yaml in [
        "",
        "   \n",
        "# only a comment\n",
        "views: []\n",
        "formulas: {}\n",
        "filters: 'file.ext == \"md\"'\n",
    ] {
        let parsed: BaseFile = parse_base("T.base", yaml).expect("parses");
        assert_eq!(parsed.views.len(), 1, "{yaml:?}");
        assert_eq!(parsed.views[0].view_type, "table", "{yaml:?}");
        assert_eq!(parsed.views[0].name, "View", "{yaml:?}");
    }
    for yaml in [
        "views:\n",
        "views: 7\n",
        "views: x\n",
        "- a\n",
        "just a string\n",
    ] {
        assert_eq!(
            parse_error(yaml),
            if yaml.starts_with('-') || yaml.starts_with("just") {
                "A base file must be a YAML mapping: T.base"
            } else {
                "A base file must define a \"views\" list: T.base"
            },
            "{yaml:?}"
        );
    }
}

#[test]
fn a_view_without_a_usable_name_is_refused() {
    for yaml in [
        "views:\n  - type: table\n",
        "views:\n  - type: table\n    name: \"\"\n",
        "views:\n  - type: table\n    name: 7\n",
        "views:\n  - type: table\n    name:\n",
    ] {
        assert_eq!(
            parse_error(yaml),
            "Missing or invalid \"name\" in view 1 in T.base",
            "{yaml:?}"
        );
    }
}

#[test]
fn top_level_and_view_filters_accept_and_refuse_differently() {
    let view_suffix = "\nviews:\n  - type: table\n    name: V\n";
    for snippet in [
        "",
        "filters:\n",
        "filters: \"\"\n",
        "filters: 0\n",
        "filters: false\n",
    ] {
        let parsed = parse_base("T.base", &format!("{snippet}{view_suffix}")).expect("parses");
        assert_eq!(parsed.filters, None, "{snippet:?}");
    }
    for snippet in ["filters: 7\n", "filters: true\n", "filters: [a]\n"] {
        assert!(
            parse_base("T.base", &format!("{snippet}{view_suffix}")).is_err(),
            "{snippet:?} is refused"
        );
    }
    let view =
        |filters: &str| format!("views:\n  - type: table\n    name: V\n    filters: {filters}\n");
    let parsed = parse_base("T.base", &view("\"\"")).expect("parses");
    assert_eq!(
        parsed.views[0].filters,
        Some(FilterNode::Expression(String::new()))
    );
    for filters in ["", "0", "false", "true", "7", "[a]", "{}"] {
        assert!(
            parse_base("T.base", &view(filters)).is_err(),
            "view filters {filters:?} is refused"
        );
    }
}

#[test]
fn group_filter_children_must_be_lists_of_filters() {
    for filters in [
        "and: [null]",
        "and: [3]",
        "and: [true]",
        "and: [[a]]",
        "and: [{foo: 1}]",
        "and: [{}]",
    ] {
        let yaml = format!("filters:\n  {filters}\nviews:\n  - type: table\n    name: V\n");
        assert!(parse_base("T.base", &yaml).is_err(), "{filters} is refused");
    }
    for filters in ["and: x", "or: 7", "not:", "and:", "not: 'a'"] {
        let yaml = format!("filters:\n  {filters}\nviews:\n  - type: table\n    name: V\n");
        assert!(parse_base("T.base", &yaml).is_err(), "{filters} is refused");
    }
    let yaml = "filters:\n  and: [a]\n  foo: 1\nviews:\n  - type: table\n    name: V\n";
    assert!(parse_base("T.base", yaml).is_err());
    let parsed = parse_base(
        "T.base",
        "filters:\n  and: []\nviews:\n  - type: table\n    name: V\n",
    )
    .expect("parses");
    assert_eq!(parsed.filters, Some(FilterNode::And(vec![])));
}

#[test]
fn empty_group_lists_match_all_none_and_all() {
    for (group, expected) in [("and", 2), ("or", 0), ("not", 2)] {
        let yaml = format!("filters:\n  {group}: []\nviews:\n  - type: table\n    name: V\n");
        let result = query_files(&[("T.base", &yaml), ("a.md", ""), ("b.md", "")]);
        assert_eq!(result.rows.len(), expected, "{group}: []");
    }
    let yaml = "views:\n  - type: table\n    name: V\n    filters: \"\"\n";
    let result = query_files(&[("T.base", yaml), ("a.md", "")]);
    assert!(
        result.rows.is_empty(),
        "an empty view filter matches nothing"
    );
}

#[test]
fn an_empty_expression_is_valid_everywhere_and_answers_null() {
    let yaml = "formulas:\n  x: ''\n  y: '   '\nviews:\n  - type: table\n    name: V\n    order: [formula.x, formula.y]\n";
    let result = query_files(&[("T.base", yaml), ("a.md", "")]);
    assert_eq!(result.rows[0].values["formula.x"], BasesValue::Null);
    assert_eq!(result.rows[0].values["formula.y"], BasesValue::Null);
    let yaml = "views:\n  - type: table\n    name: V\n    summaries:\n      file.name: ''\n";
    assert!(parse_base("T.base", yaml).is_ok());
    let result = query_files(&[("T.base", yaml), ("a.md", "")]);
    assert_eq!(result.rows.len(), 1);
}

#[test]
fn order_must_be_a_list_of_strings_when_written() {
    let view = |order: &str| format!("views:\n  - type: table\n    name: V\n    order: {order}\n");
    assert_eq!(
        parse_base("T.base", &view("[a, b]")).expect("parses").views[0].order,
        Some(vec!["a".to_string(), "b".to_string()])
    );
    for order in ["", "7", "x", "[a, 7]", "[null]"] {
        assert!(
            parse_base("T.base", &view(order)).is_err(),
            "order {order:?} is refused"
        );
    }
}

#[test]
fn formulas_and_summaries_must_hold_strings() {
    for yaml in [
        "formulas:\n  x: 7\nviews:\n  - type: table\n    name: V\n",
        "summaries:\n  x: 7\nviews:\n  - type: table\n    name: V\n",
        "views:\n  - type: table\n    name: V\n    summaries:\n      x: 7\n",
        "views:\n  - type: table\n    name: V\n    summaries:\n",
    ] {
        assert!(parse_base("T.base", yaml).is_err(), "{yaml:?} is refused");
    }
    for yaml in [
        "formulas:\nviews:\n  - type: table\n    name: V\n",
        "summaries:\nviews:\n  - type: table\n    name: V\n",
    ] {
        assert!(parse_base("T.base", yaml).is_ok(), "{yaml:?} parses");
    }
}

#[test]
fn property_entries_may_be_null_or_lists_but_not_scalars() {
    let parsed = parse_base(
        "T.base",
        "properties:\n  note.x:\n  note.y: [1, 2]\nviews:\n  - type: table\n    name: V\n",
    )
    .expect("parses");
    assert!(!parsed.properties.contains_key("note.x"));
    assert_eq!(parsed.properties["note.y"].display_name, None);
    for yaml in [
        "properties:\n  note.x: 7\nviews:\n  - type: table\n    name: V\n",
        "properties:\n  note.x: text\nviews:\n  - type: table\n    name: V\n",
    ] {
        assert!(parse_base("T.base", yaml).is_err(), "{yaml:?} is refused");
    }
}

#[test]
fn a_string_limit_is_ignored_and_a_fractional_one_is_kept() {
    let parsed = parse_base(
        "T.base",
        "views:\n  - type: table\n    name: V\n    limit: \"2\"\n",
    )
    .expect("parses");
    assert_eq!(parsed.views[0].limit, None);
    let parsed = parse_base(
        "T.base",
        "views:\n  - type: table\n    name: V\n    limit: 2.5\n",
    )
    .expect("parses");
    assert_eq!(parsed.views[0].limit, Some(2.5));
}

#[test]
fn sort_entries_need_an_exact_direction_and_column_wins() {
    let view = |sort: &str| format!("views:\n  - type: table\n    name: V\n    sort:\n{sort}");
    assert_eq!(
        parse_base(
            "T.base",
            &view("      - property: file.name\n        direction: DESC\n")
        )
        .expect("parses")
        .views[0]
            .sort,
        Some(vec![bases_mcp::base::SortEntry {
            property: "file.name".into(),
            direction: Direction::Desc,
        }])
    );
    for sort in [
        "      - property: file.name\n",
        "      - property: file.name\n        direction: desc\n",
        "      - property: \"\"\n        direction: ASC\n",
        "      - notamapping\n",
    ] {
        assert!(
            parse_base("T.base", &view(sort)).expect("parses").views[0]
                .sort
                .as_ref()
                .unwrap()
                .is_empty(),
            "{sort:?} entry is ignored"
        );
    }
    assert_eq!(
        parse_base(
            "T.base",
            "views:\n  - type: table\n    name: V\n    sort: 7\n"
        )
        .expect("parses")
        .views[0]
            .sort,
        None,
        "a non-list sort is ignored"
    );
    assert!(
        parse_base("T.base", &view("      -\n")).is_err(),
        "a null sort entry is refused"
    );
    let parsed = parse_base(
        "T.base",
        &view("      - property: note.status\n        column: file.name\n        direction: ASC\n"),
    )
    .expect("parses");
    assert_eq!(
        parsed.views[0].sort.as_ref().unwrap()[0].property,
        "file.name"
    );
    let parsed = parse_base(
        "T.base",
        &view("      - property: note.status\n        column: \"\"\n        direction: ASC\n"),
    )
    .expect("parses");
    assert_eq!(
        parsed.views[0].sort.as_ref().unwrap()[0].property,
        "note.status"
    );
}

#[test]
fn group_by_must_hold_both_keys_with_usable_values() {
    let view =
        |group_by: &str| format!("views:\n  - type: table\n    name: V\n    groupBy: {group_by}\n");
    for group_by in ["", "g", "7", "{property: g}", "{direction: ASC}", "[]"] {
        assert!(
            parse_base("T.base", &view(group_by)).is_err(),
            "groupBy {group_by:?} is refused"
        );
    }
    for group_by in [
        "{property: \"\", direction: ASC}",
        "{property: 7, direction: ASC}",
        "{property: g, direction: desc}",
    ] {
        assert_eq!(
            parse_base("T.base", &view(group_by)).expect("parses").views[0].group_by,
            None,
            "groupBy {group_by:?} is ignored"
        );
    }
}

#[test]
fn group_order_is_kept_only_with_an_effective_group_by() {
    let parsed = parse_base(
        "T.base",
        "views:\n  - type: table\n    name: V\n    groupBy: {property: g, direction: ASC}\n    groupOrder: [1, two]\n",
    )
    .expect("parses");
    assert_eq!(parsed.views[0].group_order.as_ref().unwrap().len(), 2);
    assert!(parsed.views[0].extra.get("groupOrder").is_none());
    for yaml in [
        "views:\n  - type: table\n    name: V\n    groupOrder: [1]\n",
        "views:\n  - type: table\n    name: V\n    groupBy: {property: g, direction: ASC}\n    groupOrder: 7\n",
        "views:\n  - type: table\n    name: V\n    groupBy: {property: g, direction: nope}\n    groupOrder: [1]\n",
    ] {
        assert_eq!(
            parse_base("T.base", yaml).expect("parses").views[0].group_order,
            None,
            "{yaml:?}"
        );
    }
}

fn eval_on(files: &[(&str, &str)], path: &str, expression: &str) -> String {
    let quoted = expression.replace('\'', "''");
    let base = format!(
        "filters: 'file.ext == \"md\"'\nformulas:\n  x: '{quoted}'\nviews:\n  - type: table\n    name: V\n    order: [formula.x]\n"
    );
    let mut owned: Vec<(&str, &str)> = files.to_vec();
    owned.push(("T.base", &base));
    let result = query_files(&owned);
    let row = result
        .rows
        .iter()
        .find(|row| row.path == path)
        .unwrap_or_else(|| panic!("no row for {path}"));
    row.values["formula.x"].to_display_string()
}

#[test]
fn links_compare_by_the_note_they_resolve_to() {
    let files: &[(&str, &str)] = &[
        ("ZzB.md", "---\nproject: []\n---\n\n# ZzB\n## Sec\n"),
        ("X.md", "---\nproject: []\n---\n"),
        ("Host.md", "---\nproject: [\"[[ZzB]]\"]\n---\n"),
    ];
    for (expression, expected) in [
        ("link(\"ZzB#Sec\") == link(\"ZzB\")", "false"),
        ("link(\"ZzB#Sec\") == link(\"ZzB#sec\")", "true"),
        ("link(\"Foo/ZzB\") == link(\"ZzB\")", "false"),
        ("link(\"Nope/X\") == link(\"X\")", "false"),
        ("link(\"ZzB.md\") == link(\"ZzB\")", "true"),
        ("link(\"ZzB\") == \"ZzB\"", "true"),
        ("link(\"ZzB\") == \"[[ZzB]]\"", "true"),
        ("link(\"ZzB\") == \"[[ZzB|Alias]]\"", "true"),
        ("link(\"ZzB\") != link(\"X\")", "true"),
        ("[link(\"ZzB.md\")] == [link(\"ZzB\")]", "true"),
        ("list([link(\"ZzB.md\")]).contains(link(\"ZzB\"))", "true"),
        ("list([link(\"ZzB#Sec\")]).contains(link(\"ZzB\"))", "false"),
        ("project.contains(link(\"ZzB\"))", "true"),
        (
            "link(\"Some Note#Head\").contains(link(\"note#head\"))",
            "true",
        ),
    ] {
        assert_eq!(
            eval_on(files, "Host.md", expression),
            expected,
            "{expression}"
        );
    }
    for (expression, expected) in [
        ("link(\"ZzB\") == file", "true"),
        ("link(\"ZzB#Sec\") == file", "true"),
        ("link(\"Nope\") == file", "false"),
        ("file == \"ZzB.md\"", "true"),
        ("file == \"ZzB\"", "false"),
        ("link(\"ZzB\").linksTo(file)", "true"),
    ] {
        assert_eq!(
            eval_on(files, "ZzB.md", expression),
            expected,
            "{expression}"
        );
    }
    assert_eq!(
        eval_on(files, "Host.md", "link(\"ZzB\").linksTo(file)"),
        "false"
    );
}

#[test]
fn has_link_resolves_its_needle_or_falls_back_to_the_raw_target() {
    let files: &[(&str, &str)] = &[
        ("ZzB.md", ""),
        ("Host.md", "[[ZzB]] [[Projects/ZzQ#^blk]]\n"),
    ];
    for (expression, expected) in [
        ("file.hasLink(\"ZzB\")", "true"),
        ("file.hasLink(\"Q/ZzB\")", "false"),
        ("file.hasLink(\"Projects/ZzQ#^blk\")", "true"),
        ("file.hasLink(\"ZzQ\")", "false"),
        ("file.hasLink(link(\"ZzB\"))", "true"),
        ("file.hasLink(link(\"ZzB#Sec\"))", "true"),
        ("file.hasLink(link(\"Projects/ZzQ#^blk\"))", "true"),
        ("file.hasLink(link(\"ZzQ\"))", "false"),
    ] {
        assert_eq!(
            eval_on(files, "Host.md", expression),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn a_fractional_limit_splices_like_javascript() {
    let notes: Vec<(String, String)> = ('A'..='H')
        .map(|letter| (format!("{letter}.md"), String::new()))
        .collect();
    for (limit, expected) in [
        ("2.5", vec!["A.md", "B.md", "H.md"]),
        ("0.5", vec!["H.md"]),
        ("2", vec!["A.md", "B.md"]),
        (
            "0",
            vec![
                "A.md", "B.md", "C.md", "D.md", "E.md", "F.md", "G.md", "H.md",
            ],
        ),
    ] {
        let base = format!("views:\n  - type: table\n    name: V\n    limit: {limit}\n");
        let mut files: Vec<(&str, &str)> = vec![("T.base", &base)];
        files.extend(
            notes
                .iter()
                .map(|(path, text)| (path.as_str(), text.as_str())),
        );
        let result = query_files(&files);
        assert_eq!(names(&result), expected, "limit {limit}");
    }
}

#[test]
fn groups_order_by_value_with_the_empty_group_last() {
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: 10\n---\n"),
        ("b.md", "---\ng: 2\n---\n"),
        ("c.md", "---\ng: 1\n---\n"),
        ("d.md", ""),
    ]);
    assert_eq!(group_keys(&result), ["1", "2", "10", "(empty)"]);
    let base = base.replace("ASC", "DESC");
    let result = query_files(&[
        ("T.base", &base),
        ("a.md", "---\ng: 10\n---\n"),
        ("b.md", "---\ng: 2\n---\n"),
        ("c.md", "---\ng: 1\n---\n"),
        ("d.md", ""),
    ]);
    assert_eq!(group_keys(&result), ["10", "2", "1", "(empty)"]);

    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: banana\n---\n"),
        ("b.md", "---\ng: Apple\n---\n"),
        ("c.md", "---\ng: cherry\n---\n"),
    ]);
    assert_eq!(group_keys(&result), ["Apple", "banana", "cherry"]);
}

#[test]
fn a_list_group_value_keeps_its_element_order() {
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: [b, a]\n---\n"),
        ("b.md", "---\ng: [a, b]\n---\n"),
    ]);
    assert_eq!(group_keys(&result), ["a, b", "b, a"]);
}

#[test]
fn links_that_resolve_to_the_same_place_share_a_group() {
    let base = "filters: 'fl != null'\nviews:\n  - type: table\n    name: V\n    order: [file.name, fl]\n    groupBy: {property: fl, direction: ASC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("ZzB.md", ""),
        ("one.md", "---\nfl: \"[[ZzB]]\"\n---\n"),
        ("two.md", "---\nfl: \"[[ZzB.md]]\"\n---\n"),
        ("three.md", "---\nfl: \"[[ZzB#Sec]]\"\n---\n"),
    ]);
    let groups = result.groups.as_ref().expect("grouped");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].key, "ZzB");
    let first: Vec<&str> = groups[0].rows.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(first, ["one.md", "two.md"]);
    let second: Vec<&str> = groups[1].rows.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(second, ["three.md"]);
}

#[test]
fn group_order_filters_rows_before_the_total_and_the_limit() {
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n    groupOrder: [10, 2]\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: 2\n---\n"),
        ("b.md", "---\ng: 10\n---\n"),
        ("c.md", "---\ng: 1\n---\n"),
        ("d.md", "---\ng: 3\n---\n"),
    ]);
    assert_eq!(names(&result), ["a.md", "b.md"]);
    assert_eq!(result.total, 2);
    assert_eq!(group_keys(&result), ["10", "2"]);

    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n    groupOrder: []\n";
    let result = query_files(&[("T.base", base), ("a.md", "---\ng: 2\n---\n")]);
    assert!(result.rows.is_empty());
    assert_eq!(result.total, 0);
    assert!(result.groups.as_ref().expect("grouped").is_empty());
}

#[test]
fn group_order_keys_are_typed_like_frontmatter() {
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n    groupOrder: [null, 1]\n";
    let result = query_files(&[
        ("T.base", base),
        ("e.md", ""),
        ("f.md", "---\ng: 1\n---\n"),
        ("h.md", "---\ng: 2\n---\n"),
    ]);
    assert_eq!(names(&result), ["e.md", "f.md"]);
    assert_eq!(group_keys(&result), ["(empty)", "1"]);

    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: ASC}\n    groupOrder: [\"b, a\"]\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: [b, a]\n---\n"),
        ("b.md", "---\ng: [a, b]\n---\n"),
    ]);
    assert_eq!(names(&result), ["a.md"]);
    assert_eq!(group_keys(&result), ["b, a"]);

    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, tags]\n    groupBy: {property: tags, direction: ASC}\n    groupOrder: [project]\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ntags: [project]\n---\n"),
        ("b.md", "---\ntags: [other]\n---\n"),
    ]);
    assert_eq!(names(&result), ["a.md"]);
}

fn loaded_vault(files: &[(&str, &str)]) -> (TempDir, Arc<Vault>) {
    let dir = TempDir::new().expect("a temp dir is writable");
    for (path, text) in files {
        put(&dir, path, text);
    }
    let source = FsVaultSource::new(dir.path()).expect("a directory is a vault root");
    let vault = Arc::new(Vault::new(Box::new(source)));
    run(vault.load()).expect("the vault loads");
    (dir, vault)
}

#[test]
fn file_links_keep_repeats_and_always_carry_a_display() {
    let (_dir, vault) = loaded_vault(&[
        ("ZzB.md", ""),
        ("ZzA.md", ""),
        (
            "Host.md",
            "---\nfl: \"[[ZzB#Sec]]\"\n---\n\n[[ZzB]] [[ZzB]] [[#Own]] [[a#b#c]] [[x|]] [[ZzB#Sec| Alias ]] [linktext](ZzA.md)\n\n![[ZzB]]\n\n![[ZzB]]\n",
        ),
    ]);
    let record = vault.note("Host.md").expect("indexed");
    assert_eq!(
        displays(&[record.frontmatter["fl"].clone()]),
        ["[[ZzB#Sec]]"],
        "the property itself carries no display"
    );
    let links = vault.links_for("Host.md");
    let shown = displays(&links);
    assert_eq!(
        shown,
        [
            "[[ZzB#Sec|ZzB > Sec]]",
            "[[ZzB|ZzB]]",
            "[[ZzB|ZzB]]",
            "[[#Own|Own]]",
            "[[a#b#c|a > b > c]]",
            "[[x]]",
            "[[ZzB#Sec|Alias]]",
            "[[ZzA.md|linktext]]",
            "[[ZzB|ZzB]]",
            "[[ZzB|ZzB]]",
        ]
    );
    let embeds = vault.embeds_for("Host.md");
    assert_eq!(displays(&embeds), ["[[ZzB|ZzB]]", "[[ZzB|ZzB]]"]);
    assert!(
        vault
            .backlinks_for("Host.md")
            .iter()
            .any(|value| value.link_target() == Some("Host.md")),
        "a self link is its own backlink"
    );
    assert_eq!(
        displays(&vault.backlinks_for("ZzB.md")),
        ["[[Host.md|Host]]"]
    );
}

#[test]
fn file_tags_read_the_body_first_and_the_frontmatter_strings_only() {
    let (_dir, vault) = loaded_vault(&[
        (
            "T1.md",
            "---\ntags: [x, 42, \"a,b\", \"sp ace\", null]\n---\n\n#inline1\n",
        ),
        ("T2.md", "---\ntags: \"one, two three\"\n---\n"),
        ("T3.md", "---\ntags: [[nest]]\n---\n"),
        ("T4.md", "---\ntags: 7\n---\n"),
        ("T5.md", "---\ntags: {a: 1}\n---\n"),
        ("T6.md", "---\ntags: [ok, null]\n---\n"),
        ("T7.md", "---\nTags: [weekend]\n---\n"),
    ]);
    assert_eq!(
        displays(&vault.tags_for("T1.md")),
        ["#inline1", "#x", "#a,b"]
    );
    assert!(vault.tags_for("T2.md").is_empty());
    assert!(vault.tags_for("T3.md").is_empty());
    assert!(vault.tags_for("T4.md").is_empty());
    assert!(vault.tags_for("T5.md").is_empty());
    assert_eq!(displays(&vault.tags_for("T6.md")), ["#ok"]);
    assert_eq!(displays(&vault.tags_for("T7.md")), ["#weekend"]);
}

#[test]
fn has_tag_matches_on_a_slash_boundary_only() {
    let files: &[(&str, &str)] = &[("T8.md", "#deep/Er/z\n")];
    for (expression, expected) in [
        ("file.hasTag(\"deep\")", "true"),
        ("file.hasTag(\"dee\")", "false"),
        ("file.hasTag(\"#deep/\")", "false"),
        ("file.hasTag(\"\")", "false"),
    ] {
        assert_eq!(
            eval_on(files, "T8.md", expression),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn a_tag_that_spells_a_date_or_a_url_is_still_a_tag_in_a_mixed_list() {
    let (_dir, resolver) = vault(&[
        (
            "T.base",
            "formulas: {t: file.tags}\nviews: [{type: table, name: V, order: [formula.t]}]\n",
        ),
        ("N.md", "---\ntags: [42, \"2024-01-01\", \"a:b\"]\n---\n"),
    ]);
    let result = run(resolver.query("T.base", &QueryOptions::default())).expect("resolves");
    assert_eq!(
        result.rows[0].values["formula.t"].to_display_string(),
        "#2024-01-01, #a:b"
    );
}

#[test]
fn a_list_of_one_link_groups_with_every_spelling_of_its_target() {
    let result = query_files(&[
        (
            "T.base",
            "filters: 'g'\nviews:\n  - type: table\n    name: V\n    order: [file.name]\n    groupBy: {property: g, direction: ASC}\n",
        ),
        ("P/X.md", ""),
        ("A.md", "---\ng: [\"[[X]]\"]\n---\n"),
        ("B.md", "---\ng: \"[[P/X]]\"\n---\n"),
    ]);
    assert_eq!(group_keys(&result).len(), 1, "{:?}", group_keys(&result));
}

#[test]
fn list_aggregates_count_only_real_numbers() {
    // Strings, booleans and nulls are IGNORED by the aggregates, never coerced:
    // `sum` skips them, `mean` still divides by the whole list length, and
    // `min`/`max` range over the numbers that remain. No numbers is null.
    let files: &[(&str, &str)] = &[("ZzB.md", ""), ("Host.md", "")];
    for (expression, expected) in [
        ("[1,\"2\",true,null].sum()", "1"),
        ("[].sum()", ""),
        ("[\"a\"].sum()", ""),
        ("[1,2,4,null].mean()", "1.75"),
        ("[1,\"2\",\"x\"].mean()", "0.3333333333333333"),
        ("[].mean()", ""),
        ("[3,\"1\",null,2].min()", "2"),
        ("[3,\"9\",null,2].max()", "3"),
        ("[\"b\",\"a\"].min()", ""),
        ("[4,1,2,null,\"9\"].median()", "2"),
        ("[1,2,3,10].median()", "2.5"),
        ("[].median()", ""),
        ("[1,2,4].stddev()", "1.247219128924647"),
        ("[1].stddev()", "0"),
        ("[].stddev()", ""),
        (
            "[date(\"2024-12-20\"), date(\"2024-01-03\"), null].earliest()",
            "2024-01-03T00:00:00",
        ),
        (
            "[date(\"2024-12-20\"), \"2025-01-03\", \"x\"].latest()",
            "2025-01-03T00:00:00",
        ),
        ("[].earliest()", ""),
        // `unique` is strict: 1 and "1" differ, true is its own value, and the
        // two nulls collapse to one.
        ("[1,\"1\",true,1,null,null].unique().length", "4"),
        (
            "[date(\"2024-01-01\"),date(\"2024-01-01 00:00:00\"),date(\"2024-01-02\")].unique().length",
            "2",
        ),
        // Links dedupe by resolved target and subpath: ZzB and ZzB.md are one
        // place, ZzB#Sec another.
        (
            "[link(\"ZzB\"),link(\"ZzB.md\"),link(\"ZzB#Sec\")].unique().length",
            "2",
        ),
    ] {
        assert_eq!(
            eval_on(files, "Host.md", expression),
            expected,
            "{expression}"
        );
    }
}

#[test]
fn number_round_scales_only_for_positive_digits() {
    // `Math.round(x * 10^digits) / 10^digits` for digits > 0, plain
    // `Math.round` otherwise — halves UP, so the float dust in 1.005 and 1.255
    // (both just under their half at 2 digits) rounds them down.
    let files: &[(&str, &str)] = &[("Host.md", "")];
    for (expression, expected) in [
        ("(2.345).round(2)", "2.35"),
        ("(1.005).round(2)", "1"),
        ("(1.255).round(2)", "1.25"),
        ("(-1.5).round()", "-1"),
        ("(12.5).round(-1)", "13"),
        ("(2.5).round()", "3"),
    ] {
        assert_eq!(
            eval_on(files, "Host.md", expression),
            expected,
            "{expression}"
        );
    }
}

/// Evaluate `expression` against a pinned clock of 2026-12-29T11:25 local.
///
/// Why pinned: duration units are read by adding the span to NOW, so only a
/// fixed clock makes the answers (month lengths, the February overflow) the
/// measured ones rather than a function of when the test runs.
fn eval_at_clock(expression: &str) -> String {
    let (_dir, vault) = loaded_vault(&[("A.md", "")]);
    let clock = parse_date_loose("2026-12-29T11:25:00").expect("the pinned clock parses");
    let ctx = EvalContext::new(vault.file_value("A.md"), clock);
    evaluate_expression(expression, &ctx)
        .expect("the expression evaluates")
        .to_display_string()
}

#[test]
fn durations_read_back_in_another_unit_against_the_clock() {
    // Obsidian adds the duration to now and takes moment's `diff(now, unit)`:
    // fixed units divide the span, days remove any UTC-offset change, and
    // months/years go through moment's monthDiff — including for spans with
    // no calendar part, which is why 36h is 0.05 months.
    for (expression, expected) in [
        ("duration(\"1M\").days", "31"),
        ("duration(\"1M\").hours", "744"),
        ("duration(\"1M\").milliseconds", "2678400000"),
        ("duration(\"1M\").years", "0.08333333333333333"),
        ("duration(\"1M\").weeks", "4.428571428571429"),
        ("duration(\"1M\")[\"days\"]", "31"),
        ("duration(\"1y\").months", "12"),
        ("duration(\"1y\").weeks", "52.142857142857146"),
        ("duration(\"1y\").days", "365"),
        ("duration(\"12M\").years", "1"),
        ("duration(\"-1M\").days", "-30"),
        ("duration(\"-1M\").months", "-1"),
        ("duration(\"36h\").months", "0.05"),
        ("duration(\"36h\").years", "0.004166666666666667"),
        ("duration(\"36h\").days", "1.5"),
        ("duration(\"36h\").minutes", "2160"),
        ("duration(\"1d\").weeks", "0.14285714285714285"),
    ] {
        assert_eq!(eval_at_clock(expression), expected, "{expression}");
    }
    // 2026-12-29 + 2M overflows February into 1 March (the `setMonth` rule for
    // ADDING), and monthDiff anchors then clamp: 62 local days, and a month
    // fraction just over 2 whose exact digits depend on whether the host zone
    // springs forward in March — so the fraction is bracketed, the days exact.
    assert_eq!(eval_at_clock("duration(\"2M\").days"), "62");
    let months: f64 = eval_at_clock("duration(\"2M\").months")
        .parse()
        .expect("months is a number");
    assert!(
        (2.03..2.04).contains(&months),
        "2M in months should be just over 2, got {months}"
    );
}

/// A Resolver over a fixture vault under `test/fixtures/<name>`.
///
/// Why the fixture directory itself: the fixture IS the vault, so pointing the
/// backend at it exercises the same path a user's vault takes, read-only.
fn fixture_resolver(name: &str) -> Arc<Resolver> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join("fixtures")
        .join(name);
    Arc::new(run(Resolver::open_dir(dir)).expect("the fixture vault opens"))
}

/// Query `base` in the fixture vault `name`.
///
/// Why through the Resolver: the fixture tests are about the whole pipeline
/// (parse, order, sort, formulas), which is what `query` runs.
fn fixture_query(name: &str, base: &str) -> QueryResult {
    run(fixture_resolver(name).query(base, &QueryOptions::default()))
        .expect("the fixture base resolves")
}

#[test]
fn hyphenated_property_ids_work_in_order_sort_summaries_and_properties() {
    // `note.my-prop` is one Property ID, not a subtraction, in every place a
    // Base names a column: the declared properties (with its display name),
    // the view order, the sort, and the summaries key. And `formula.ab` is not
    // `formula.a` plus a suffix: a -> b -> ab is a chain, not a false cycle.
    let resolver = fixture_resolver("property-ids");
    let result =
        run(resolver.query("PropertyIds.base", &QueryOptions::default())).expect("resolves");
    let base = run(resolver.load_base("PropertyIds.base")).expect("loads");
    // Sorted by the hyphenated property ascending: Beta (1) before Alpha (2).
    assert_eq!(names(&result), ["Notes/Beta.md", "Notes/Alpha.md"]);
    for row in &result.rows {
        assert_eq!(
            row.values["formula.a"].to_display_string(),
            "1",
            "{} formula.a",
            row.path
        );
        assert_eq!(
            row.values["formula.b"].to_display_string(),
            "1",
            "{} formula.b",
            row.path
        );
        assert_eq!(
            row.values["formula.score-code"].to_display_string(),
            "1",
            "{} formula.score-code",
            row.path
        );
    }
    let markdown = render_markdown(&base, &result, RenderStyle::Structured).expect("renders");
    assert!(
        markdown.contains("My Prop"),
        "the configured display name is not the header: {markdown}"
    );
    let footer: Vec<&str> = markdown
        .lines()
        .last()
        .expect("a footer line")
        .split('|')
        .map(str::trim)
        .collect();
    // file.name blank, my-prop Sum 1+2, status-code none, score-code Sum 1+1.
    assert_eq!(footer[2], "3", "my-prop summary: {markdown}");
    assert_eq!(footer[4], "2", "score-code summary: {markdown}");
}

#[test]
fn mixed_tag_shapes_read_only_the_string_elements() {
    // Frontmatter `tags` in every shape Obsidian meets: only the STRING
    // elements become tags (body tags first), commas are not separators, and
    // a shape with no string elements is simply no tags.
    let result = fixture_query("mixed-tags", "MixedTags.base");
    let shown: std::collections::BTreeMap<&str, String> = result
        .rows
        .iter()
        .map(|row| {
            (
                row.path.as_str(),
                row.values["formula.t"].to_display_string(),
            )
        })
        .collect();
    assert_eq!(
        shown["Notes/N1.md"], "#inline1, #x, #a,b",
        "body tag first, then the string elements"
    );
    assert_eq!(shown["Notes/N2.md"], "", "a spaced string is not a tag");
    assert_eq!(shown["Notes/N3.md"], "", "a nested list holds no tag");
    assert_eq!(shown["Notes/N4.md"], "", "a bare number is not a tag");
    assert_eq!(shown["Notes/N5.md"], "", "a mapping is not a tag");
    assert_eq!(shown["Notes/N6.md"], "#ok", "null elements are dropped");
}

#[test]
fn a_note_linking_itself_has_link_to_itself_and_is_its_own_backlink() {
    // A self-link — spelled `[[Self]]` or `[[#Own]]` — resolves to the note it
    // sits in, so the note hasLink itself and appears among its own backlinks;
    // a note that merely links elsewhere does neither.
    let result = fixture_query("self-links", "SelfLinks.base");
    let by_path: std::collections::BTreeMap<&str, &bases_mcp::base::ResolvedRow> = result
        .rows
        .iter()
        .map(|row| (row.path.as_str(), row))
        .collect();
    assert_eq!(
        by_path["Notes/Self.md"].values["formula.has_self"].to_display_string(),
        "true"
    );
    assert_eq!(
        by_path["Notes/Other.md"].values["formula.has_self"].to_display_string(),
        "false"
    );
    assert!(
        by_path["Notes/Self.md"].values["formula.own_backlinks"]
            .to_display_string()
            .contains("[[Notes/Self.md|Self]]"),
        "Self is not its own backlink: {:?}",
        by_path["Notes/Self.md"].values["formula.own_backlinks"]
    );
}

#[test]
fn null_and_malformed_filter_children_are_refused() {
    // A null child is not dropped and a scalar group is not an expression:
    // both are refused rather than quietly meaning "no filter".
    for filters in [
        "and: [null]",
        "or: [3]",
        "and: 'file.ext == \"md\"'",
        "not: []\n      foo: 1",
    ] {
        let yaml = format!("filters:\n  {filters}\nviews:\n  - type: table\n    name: V\n");
        assert!(
            parse_base("T.base", &yaml).is_err(),
            "filters {filters:?} is refused"
        );
    }
}

#[test]
fn limit_applies_to_the_sorted_rows_before_grouping() {
    // The limit cuts the sorted ROWS, then grouping happens over what is left:
    // a per-group limit would keep two rows of the second group too.
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    limit: 2\n    groupBy: {property: g, direction: ASC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: 1\n---\n"),
        ("b.md", "---\ng: 1\n---\n"),
        ("c.md", "---\ng: 2\n---\n"),
        ("d.md", "---\ng: 2\n---\n"),
    ]);
    assert_eq!(names(&result), ["a.md", "b.md"]);
    let groups = result.groups.as_ref().expect("grouped");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].rows.len(), 2);
}

#[test]
fn earliest_summary_keeps_the_local_midnight_the_property_holds() {
    // A frontmatter date is LOCAL midnight in any timezone; `earliest` must
    // answer that midnight with a time, not a UTC rebuild that lands on the
    // previous day east of Greenwich — which is why this asserts the exact
    // datetime string rather than the day.
    let (_dir, resolver) = vault(&[
        (
            "T.base",
            "views:\n  - type: table\n    name: V\n    order: [file.name, note.due]\n    summaries:\n      note.due: Earliest\n",
        ),
        ("a.md", "---\ndue: 2024-12-20\n---\n"),
        ("b.md", "---\ndue: 2024-01-03\n---\n"),
    ]);
    let base = run(resolver.load_base("T.base")).expect("loads");
    let result = run(resolver.query("T.base", &QueryOptions::default())).expect("resolves");
    let markdown = render_markdown(&base, &result, RenderStyle::Structured).expect("renders");
    assert!(
        markdown.contains("2024-01-03T00:00:00"),
        "earliest lost its local midnight: {markdown}"
    );
}

#[test]
fn link_summaries_resolve_through_the_service() {
    // `Unique` over a link column counts PLACES through the vault: `[[ZzB]]`
    // and `[[ZzB.md]]` are one link, so the footer answers 1 — a render with
    // no vault behind it would compare raw spellings and answer 2.
    let (_dir, resolver) = vault(&[
        (
            "T.base",
            "filters: 'fl != null'\nviews:\n  - type: table\n    name: V\n    order: [file.name, note.fl]\n    summaries:\n      note.fl: Unique\n",
        ),
        ("ZzB.md", ""),
        ("Host.md", "![[T.base]]\n"),
        ("one.md", "---\nfl: \"[[ZzB]]\"\n---\n"),
        ("two.md", "---\nfl: \"[[ZzB.md]]\"\n---\n"),
    ]);
    let view =
        run(resolver.read_note("Host.md", NoteOptions::projection())).expect("the host note reads");
    assert!(
        view.content.lines().any(|line| {
            line.split('|')
                .nth(2)
                .is_some_and(|cell| cell.trim() == "1")
        }),
        "the link Unique summary did not resolve to one place:\n{}",
        view.content
    );
}

#[test]
fn only_the_md_of_a_link_is_optional() {
    let (_dir, vault) = loaded_vault(&[
        ("Foo.md", ""),
        ("Foo.base", "views: []\n"),
        ("v1.2.md", ""),
        ("Dots.md", ""),
        ("ToBase.md", "[[Foo.base]] ![[Foo.base]] [[foo.BASE]]"),
        ("ToPdf.md", "[[Foo.pdf]] [[Dots.v3]]"),
        ("ToNote.md", "[[Foo]]"),
        ("ToUpper.md", "[[Foo.MD]]"),
        ("ToVersion.md", "[[V1.2]]"),
        ("ToPrefix.md", "[[v1]]"),
    ]);
    assert_eq!(
        displays(&vault.backlinks_for("Foo.md")),
        ["[[ToNote.md|ToNote]]", "[[ToUpper.md|ToUpper]]"]
    );
    assert_eq!(
        displays(&vault.backlinks_for("v1.2.md")),
        ["[[ToVersion.md|ToVersion]]"]
    );
    assert!(vault.backlinks_for("Dots.md").is_empty());
    assert_eq!(vault.resolve("Foo.base"), None);
    assert_eq!(vault.resolve("Foo.pdf"), None);
    assert_eq!(vault.resolve("v1.2").as_deref(), Some("v1.2.md"));
    assert_eq!(vault.resolve_base("foo.BASE").as_deref(), Some("Foo.base"));
}

#[test]
fn frontmatter_links_are_listed_as_written_and_not_by_key() {
    let (_dir, vault) = loaded_vault(&[(
        "Host.md",
        "---\nzeta: \"[[B]]\"\nalpha: \"[[A]]\"\ntags: [\"[[tag]]\"]\nnest:\n  y: \"[[B|ny]]\"\n  b: [\"[[A|n1]]\", \"[[B|n2]]\"]\n  a: \"[[A|na]]\"\n10: \"[[B|ten]]\"\n2: \"[[A|two]]\"\n---\n[[A|body]] ![[B|embed]]\n",
    )]);
    assert_eq!(
        displays(&vault.links_for("Host.md")),
        [
            "[[A|two]]",
            "[[B|ten]]",
            "[[B|B]]",
            "[[A|A]]",
            "[[tag|tag]]",
            "[[B|ny]]",
            "[[A|n1]]",
            "[[B|n2]]",
            "[[A|na]]",
            "[[A|body]]",
            "[[B|embed]]",
        ]
    );
}

#[test]
fn a_duration_formula_read_from_another_formula_uses_the_clock_too() {
    let base = "formulas:\n  d: 'duration(\"1y\")'\n  months: 'formula.d.months'\n  same: '[file, file].unique().length'\nviews:\n  - type: table\n    name: V\n    order: [formula.months, formula.same]\n";
    let result = query_files(&[("T.base", base), ("a.md", "")]);
    assert_eq!(
        displays(&[
            result.rows[0].values["formula.months"].clone(),
            result.rows[0].values["formula.same"].clone(),
        ]),
        ["12", "1"]
    );
}

#[test]
fn a_hash_inside_a_wikilink_is_not_a_tag() {
    let (_dir, vault) = loaded_vault(&[(
        "T.md",
        "[[#Own]] [[A#Sec|#alias]] [[A| #al2]] ![[#emb]] [[#open [md #intext](A.md) [ #sp ] [#br]\n",
    )]);
    assert_eq!(displays(&vault.tags_for("T.md")), ["#intext", "#sp", "#br"]);
}

#[test]
fn a_cell_without_text_is_null_and_a_null_inside_a_value_is_spelt_out() {
    let base = "formulas:\n  empty: '\"\"'\n  none: '[]'\n  nested: '[[]]'\n  held: '[1, null]'\n  joined: '[1, null].join(\"-\")'\nviews:\n  - type: table\n    name: V\n    order: [note.m, formula.empty, formula.none, formula.nested, formula.held, formula.joined]\n";
    let (_dir, resolver) = vault(&[
        ("T.base", base),
        ("a.md", "---\nm: {a: null, b: 2, c: [null], d: x}\n---\n"),
    ]);
    let rows = run(async {
        let base = resolver.load_base("T.base").await?;
        let result = resolver.query("T.base", &QueryOptions::default()).await?;
        Ok::<_, bases_mcp::error::BasesError>(resolver.to_json(&result, &base))
    })
    .expect("the Base answers");
    assert_eq!(
        rows[0],
        serde_json::json!({
            "path": "a.md",
            "m": r#"{"a":"null","b":"2","c":"null","d":"x"}"#,
            "empty": null,
            "none": null,
            "nested": null,
            "held": "1, null",
            "joined": "1-null",
        })
    );
}

#[test]
fn a_map_in_a_map_is_json_in_json_until_that_would_run_away() {
    let nested = |levels: usize| {
        (0..levels).fold(BasesValue::String("a\"b".into()), |inner, _| {
            BasesValue::Namespace(Arc::new(BTreeMap::from([("k".to_string(), inner)])))
        })
    };
    assert_eq!(
        nested(2).to_display_string(),
        r#"{"k":"{\"k\":\"a\\\"b\"}"}"#,
        "as Obsidian writes it"
    );
    // Doubling per level, sixty levels would be 2^60 bytes.
    let deep = nested(60).to_display_string();
    assert!(deep.len() < 1024, "{} bytes", deep.len());
    // Each map here is small enough alone; together they are not.
    let many = BasesValue::List(vec![nested(12); 1_000]).to_display_string();
    assert!(many.len() < 1024 * 1024, "{} bytes", many.len());
}

#[test]
fn the_last_pipe_ends_the_target_of_a_link_value_and_the_first_that_of_a_link_entry() {
    let base = "formulas:\n  text: 'note.fl == \"[[A|b|c]]\"'\n  last: 'note.fl == link(\"A|b\")'\n  first: 'note.fl == link(\"A\")'\n  entry: 'file.hasLink(\"A\")'\nviews:\n  - type: table\n    name: V\n    filters: 'file.name == \"host\"'\n    order: [formula.text, formula.last, formula.first, formula.entry]\n";
    let result = query_files(&[
        ("T.base", base),
        ("A.md", ""),
        ("host.md", "---\nfl: \"[[A|b|c]]\"\n---\n"),
    ]);
    let row = &result.rows[0].values;
    let answers: Vec<BasesValue> = ["text", "last", "first", "entry"]
        .iter()
        .map(|name| row[&format!("formula.{name}")].clone())
        .collect();
    assert_eq!(displays(&answers), ["true", "true", "false", "true"]);
}

#[test]
fn a_group_order_entry_of_text_is_compared_with_the_values_text() {
    let kept = |order: &str| {
        let base = format!(
            "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {{property: g, direction: ASC}}\n    groupOrder: {order}\n"
        );
        let result = query_files(&[
            ("T.base", &base),
            ("blank.md", "---\ng: \"\"\n---\n"),
            ("list.md", "---\ng: []\n---\n"),
            ("missing.md", ""),
            ("null.md", "---\ng: \"null\"\n---\n"),
            ("word.md", "---\ng: (empty)\n---\n"),
        ]);
        names(&result).join(" ")
    };
    assert_eq!(kept("[\"\"]"), "blank.md list.md");
    assert_eq!(kept("[null]"), "missing.md");
    assert_eq!(kept("[\"null\"]"), "missing.md null.md");
    assert_eq!(kept("[\"(empty)\"]"), "word.md");
}

#[test]
fn the_text_empty_in_brackets_is_a_group_of_its_own() {
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, g]\n    groupBy: {property: g, direction: DESC}\n";
    let result = query_files(&[
        ("T.base", base),
        ("a.md", "---\ng: (empty)\n---\n"),
        ("b.md", ""),
    ]);
    assert_eq!(group_keys(&result), ["(empty)", "(empty)"]);
}

#[test]
fn summaries_of_columns_the_view_does_not_show_print_no_footer() {
    let render = |summaries: &str| {
        let text =
            format!("views:\n  - type: table\n    name: V\n    order: [file.name]\n{summaries}");
        let base = parse_base("T.base", &text).expect("parses");
        let result = query_files(&[("T.base", &text), ("a.md", "---\nn: 1\n---\n")]);
        render_markdown(&base, &result, RenderStyle::Structured).expect("renders")
    };
    assert_eq!(render("    summaries: {n: Sum}\n"), render(""));
}

#[test]
fn maps_are_equal_by_what_they_hold() {
    let base = "formulas:\n  twice: '[note.m, note.m].unique().length'\n  alike: '[note.m, note.n].unique().length'\n  typed: '[note.m, note.o].unique().length'\n  equal: 'note.m == note.n'\nviews:\n  - type: table\n    name: V\n    order: [formula.twice, formula.alike, formula.typed, formula.equal]\n";
    let result = query_files(&[
        ("T.base", base),
        (
            "a.md",
            "---\nm: {a: 1, b: x}\nn: {a: 1, b: x}\no: {a: \"1\", b: x}\n---\n",
        ),
    ]);
    let row = &result.rows[0].values;
    let answers: Vec<BasesValue> = ["twice", "alike", "typed", "equal"]
        .iter()
        .map(|name| row[&format!("formula.{name}")].clone())
        .collect();
    assert_eq!(displays(&answers), ["1", "1", "2", "true"]);
}

#[test]
fn a_frontmatter_string_that_is_all_one_markdown_link_is_a_link() {
    let entries = |text: &str| {
        let host = format!("---\nk: '{text}'\n---\n");
        let (_dir, vault) = loaded_vault(&[("T.md", ""), ("A B.md", ""), ("Host.md", &host)]);
        displays(&vault.links_for("Host.md")).join(" ")
    };
    for (text, shown) in [
        ("[Biz](T.md)", "[[T.md|Biz]]"),
        ("[](T.md)", "[[T.md]]"),
        ("[Biz](A%20B.md)", "[[A B.md|Biz]]"),
        ("[Biz](<A B.md>)", "[[A B.md|Biz]]"),
        ("[Biz](T.md \"title\")", "[[T.md|Biz]]"),
        ("[Biz](A B.md)", "[[A|Biz]]"),
        ("[a [n] b](T.md)", "[[T.md|a [n] b]]"),
        ("[Biz](#Own)", "[[#Own|Biz]]"),
        ("see [Biz](T.md)", ""),
        ("[Biz](T.md) x", ""),
        ("![Biz](T.md)", ""),
        ("[u](https://x.y/z)", ""),
        ("[m](mailto:a@b)", ""),
        ("[x]()", ""),
        ("[[]]", ""),
        ("see [[T]]", ""),
    ] {
        assert_eq!(entries(text), shown, "{text}");
    }
    let (_dir, vault) = loaded_vault(&[
        ("T.md", ""),
        ("Host.md", "---\nk: \"[Biz](./T.md)\"\n---\n"),
    ]);
    assert_eq!(displays(&vault.backlinks_for("T.md")), ["[[Host.md|Host]]"]);
}

#[test]
fn a_shared_name_leads_a_link_and_a_property_to_the_note_near_them() {
    let near = "---\np: \"[[Dup]]\"\n---\n[[Dup]]\n";
    let (_dir, vault) = loaded_vault(&[
        ("a/Dup.md", ""),
        ("b/sub/Dup.md", ""),
        ("Root.md", near),
        ("b/Near.md", near),
    ]);
    assert_eq!(
        displays(&vault.backlinks_for("a/Dup.md")),
        ["[[Root.md|Root]]"]
    );
    assert_eq!(
        displays(&vault.backlinks_for("b/sub/Dup.md")),
        ["[[b/Near.md|Near]]"]
    );

    let base = "formulas:\n  reaches: 'note.p.asFile().path'\n  root: 'note.p == link(\"Dup\")'\n  entry: 'file.links[0] == note.p'\n  written: 'note.p == \"Dup\"'\nviews:\n  - type: table\n    name: V\n    filters: 'file.hasProperty(\"p\")'\n    order: [file.name, formula.reaches, formula.root, formula.entry, formula.written]\n";
    let result = query_files(&[
        ("T.base", base),
        ("a/Dup.md", ""),
        ("b/sub/Dup.md", ""),
        ("Root.md", near),
        ("b/Near.md", near),
    ]);
    let answers: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            ["reaches", "root", "entry", "written"]
                .iter()
                .map(|name| row.values[&format!("formula.{name}")].to_display_string())
                .collect()
        })
        .collect();
    assert_eq!(
        answers,
        [
            ["b/sub/Dup.md", "false", "true", "true"],
            ["a/Dup.md", "true", "true", "true"],
        ]
    );
}

#[test]
fn a_property_link_follows_when_a_nearer_note_of_that_name_appears() {
    let (dir, vault) = loaded_vault(&[
        ("a/Dup.md", ""),
        ("b/Near.md", "---\np: \"[[Dup]]\"\n---\n"),
    ]);
    let destination = || {
        vault.note("b/Near.md").expect("indexed").frontmatter["p"]
            .link_target()
            .map(str::to_string)
    };
    assert_eq!(destination().as_deref(), Some("a/Dup.md"));
    put(&dir, "b/Dup.md", "");
    run(vault.refresh_note("b/Dup.md")).expect("the note is indexed");
    assert_eq!(destination().as_deref(), Some("b/Dup.md"));
    assert!(vault.backlinks_for("a/Dup.md").is_empty());
}

#[test]
fn a_link_reads_the_same_in_a_table_in_the_body_and_in_the_frontmatter() {
    for (text, shown) in [
        (r"[[T\|Alias]]", "[[T|Alias]]"),
        (r"[[T\|a|b]]", "[[T|a|b]]"),
        ("[[T\u{a0}B]]", "[[T B|T B]]"),
        ("[[ T ]]", "[[T|T]]"),
        ("[[|alias]]", "[[|alias||alias]]"),
        ("[x](T%20B.md)", "[[T B.md|x]]"),
        ("[x](T%23B.md)", "[[T%23B.md|x]]"),
        ("[x](T.md%23Sec)", "[[T.md%23Sec|x]]"),
    ] {
        let (_dir, vault) = loaded_vault(&[
            ("Table.md", &format!("| h |\n| --- |\n| {text} |\n")),
            ("Property.md", &format!("---\nk: '{text}'\n---\n")),
        ]);
        assert_eq!(displays(&vault.links_for("Table.md")), [shown], "{text}");
        assert_eq!(displays(&vault.links_for("Property.md")), [shown], "{text}");
    }
}
