//! Behaviour read off Obsidian 1.16.2, end to end.
//!
//! Every expected value is a CLI answer or a rule in the shipped bundle;
//! `docs/divergences.md` has the tables.

mod common;

use std::fs;
use std::sync::Arc;

use bases_mcp::base::{BaseFile, Direction, FilterNode, QueryOptions, QueryResult, parse_base};
use bases_mcp::service::Resolver;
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
