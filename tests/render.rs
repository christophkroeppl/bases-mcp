//! Markdown rendering, and the Projection round-trip.
//!
//! Three things are pinned here.
//!
//! The first is the FLAT / STRUCTURED split. `flat` is byte-compared against
//! `obsidian base:query format=md`, so its centring, its column widths and the
//! fact that it drops `groupBy` and `summaries` are all load-bearing: they are
//! what makes it a parity surface rather than a rendering style. `structured` is
//! the Projection, keeps what the CLI throws away, and left-aligns instead. These
//! tests exist so neither surface drifts into the other, so most of them assert
//! EXACT output rather than looking for a substring.
//!
//! The second is that a ```base-rendered fence never reaches disk. It is an
//! intermediate form on its way back to the region it replaced, and Obsidian
//! would keep it as an inert block -- a dead copy of the rendered rows sitting in
//! the note. Round-tripping an untouched Projection has to be silent, or the
//! designed flow comes back `partial-with-errors` and an agent learns to ignore
//! refusals.
//!
//! The third is that `reconcile_note` never changes or removes a Base region,
//! including the awkward one: an inline ```base fence carries no `path=`, so
//! pairing falls back to position plus the pinned view. `Root Project.md` in the
//! testing vault has one of those and is the case that caught it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::TimeZone;
use chrono::Utc;

use bases_mcp::base::{BaseFile, BaseView, PropertyConfig, QueryGroup, QueryResult, ResolvedRow};
use bases_mcp::note::{RENDER_FENCE_LANG, is_base_region, parse_note_with_embeds};
use bases_mcp::render::markdown::{RenderStyle, display_width, render_columns, render_markdown};
use bases_mcp::render::project::{
    FenceProvenance, RENDER_FENCE, base_regions, fence_info, parse_fence_info, project,
    reconcile_note, refuse_reconciled, wrap_in_fence,
};
use bases_mcp::value::{BasesDate, BasesValue};
use serde_yaml::Mapping;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A Base with nothing declared. Every label below is then a probed default.
fn base() -> BaseFile {
    BaseFile {
        filters: None,
        formulas: BTreeMap::new(),
        properties: BTreeMap::new(),
        summaries: BTreeMap::new(),
        views: Vec::new(),
        extra: Mapping::new(),
    }
}

/// A view whose columns are `file.name` and `status`. Only the layout and the
/// column order are stated, because those are all a renderer reads.
fn view(view_type: &str) -> BaseView {
    BaseView {
        view_type: view_type.to_string(),
        name: "V".to_string(),
        limit: None,
        filters: None,
        order: Some(vec!["file.name".to_string(), "status".to_string()]),
        group_by: None,
        group_order: None,
        sort: None,
        summaries: None,
        extra: Mapping::new(),
    }
}

fn row(path: &str, name: &str, status: &str) -> ResolvedRow {
    ResolvedRow {
        path: path.to_string(),
        formula: std::sync::Arc::new(BTreeMap::new()),
        values: std::sync::Arc::new(BTreeMap::from([
            (
                "file.name".to_string(),
                BasesValue::String(name.to_string()),
            ),
            (
                "note.status".to_string(),
                BasesValue::String(status.to_string()),
            ),
        ])),
    }
}

const BETA: &str = "Beta";
const ALPHA: &str = "Alpha";

fn rows() -> Vec<ResolvedRow> {
    vec![
        row("Tickets/B.md", BETA, "active"),
        row("Root A.md", ALPHA, "done"),
    ]
}

/// The two groups, keyed the way a `groupBy` on a formula renders them.
fn groups() -> Vec<QueryGroup> {
    vec![
        QueryGroup {
            key: "1 – high".to_string(),
            rows: vec![rows()[0].clone()],
        },
        QueryGroup {
            key: "2 – normal".to_string(),
            rows: vec![rows()[1].clone()],
        },
    ]
}

/// A resolved query over [`rows`], rendered as `view_type`.
fn result(view_type: &str) -> QueryResult {
    grouped(view_type, None)
}

/// The same, with groups.
fn grouped(view_type: &str, groups: Option<Vec<QueryGroup>>) -> QueryResult {
    let all = rows();
    QueryResult {
        base_path: "T.base".to_string(),
        view: view(view_type),
        rows: match &groups {
            None => all.clone(),
            Some(groups) => groups.iter().flat_map(|g| g.rows.clone()).collect(),
        },
        total: all.len(),
        groups,
        context: None,
        clock: bases_mcp::evaluator::query_clock(),
        warnings: Vec::new(),
    }
}

/// The same, with the view's summaries set.
fn summarised(view_type: &str, summaries: &[(&str, &str)]) -> QueryResult {
    let mut result = result(view_type);
    result.view.summaries = Some(
        summaries
            .iter()
            .map(|(id, spec)| (id.to_string(), spec.to_string()))
            .collect(),
    );
    result
}

/// The same, but the rows are replaced -- for columns the two fixed rows do not
/// carry.
fn with_rows(view_type: &str, order: &[&str], rows: Vec<ResolvedRow>) -> QueryResult {
    let mut result = result(view_type);
    result.view.order = Some(order.iter().map(|id| id.to_string()).collect());
    result.total = rows.len();
    result.rows = rows;
    result
}

/// A resolved row holding one numeric column, with `null` for an absent one.
fn numeric_row(path: &str, value: Option<f64>) -> ResolvedRow {
    ResolvedRow {
        path: path.to_string(),
        formula: std::sync::Arc::new(BTreeMap::new()),
        values: std::sync::Arc::new(BTreeMap::from([(
            "note.n".to_string(),
            value.map_or(BasesValue::Null, BasesValue::Number),
        )])),
    }
}

/// The summary footer's last line, which is the whole summarised value.
fn summary_line(markdown: &str) -> &str {
    markdown
        .lines()
        .last()
        .expect("a render always emits lines")
}

fn render(base: &BaseFile, result: &QueryResult, style: RenderStyle) -> String {
    render_markdown(base, result, style).expect("the fixture only uses built-in summaries")
}

/// The flat surface for any view type: one centred table, whatever the view is.
const FLAT_TABLE: &str = r#"| file name | status |
| --------- | ------ |
|   Beta    | active |
|   Alpha   |  done  |"#;

/// The same view, `structured`: same table, left-aligned, no centring.
const STRUCTURED_TABLE: &str = r#"| file name | status |
| --------- | ------ |
| Beta      | active |
| Alpha     | done   |"#;

/// A grouped structured table: a bold header and a table per group.
const STRUCTURED_GROUPED: &str = r#"**1 – high**

| file name | status |
| --------- | ------ |
| Beta      | active |

**2 – normal**

| file name | status |
| --------- | ------ |
| Alpha     | done   |
"#;

/// A grouped structured list.
const STRUCTURED_GROUPED_LIST: &str = r#"**1 – high**

- Beta
  - status: active

**2 – normal**

- Alpha
  - status: done
"#;

/// A structured table with a `Unique` footer, sharing the table's column widths.
const SUMMARISED_TABLE: &str = r#"| file name | status |
| --------- | ------ |
| Beta      | active |
| Alpha     | done   |

| file name | status |
| --------- | ------ |
|           | 2      |"#;

// ---------------------------------------------------------------------------
// Flat: the format=md parity surface
// ---------------------------------------------------------------------------

/// Obsidian escapes `|` as `\|` in a header AND a body cell; we match the
/// bytes. See `docs/divergences.md`.
#[test]
fn a_pipe_in_a_cell_is_escaped_as_obsidian_escapes_it() {
    let mut base = base();
    base.properties.insert(
        "note.status".to_string(),
        PropertyConfig {
            display_name: Some("Stat|us".to_string()),
            extra: Mapping::new(),
        },
    );
    let markdown = render(
        &base,
        &with_rows(
            "table",
            &["file.name", "status"],
            vec![row("P.md", "Pipe", "A|B")],
        ),
        RenderStyle::Flat,
    );
    assert_eq!(
        markdown,
        "| file name | Stat\\|us |\n| --------- | -------- |\n|   Pipe    |   A\\|B   |"
    );
}

/// A newline is NOT escaped: it splits the row, as it does in the CLI. Turning
/// it into `<br>` would be a silent divergence.
#[test]
fn a_newline_in_a_cell_splits_the_row_as_it_does_in_the_cli() {
    let markdown = render(
        &base(),
        &with_rows(
            "table",
            &["file.name", "status"],
            vec![row("P.md", "NL", "A\nB")],
        ),
        RenderStyle::Flat,
    );
    assert!(
        markdown.contains("A\nB"),
        "the newline must survive verbatim: {markdown:?}"
    );
}

#[test]
fn flat_renders_one_centred_table_for_every_view_type() {
    // `list` is a TABLE here, not a markdown list. That is the whole point of
    // the split: this surface reproduces the CLI, which has one table layout.
    for view_type in ["table", "cards", "kanban", "list", "map"] {
        let markdown = render(&base(), &result(view_type), RenderStyle::Flat);
        assert_eq!(markdown, FLAT_TABLE, "{view_type} is not the flat table");
        assert!(
            !markdown.contains("- Alpha"),
            "{view_type} leaked a list bullet"
        );
        assert!(markdown.contains(ALPHA));
    }
}

#[test]
fn flat_drops_group_headers() {
    let markdown = render(
        &base(),
        &grouped("table", Some(groups())),
        RenderStyle::Flat,
    );
    assert_eq!(markdown, FLAT_TABLE, "the groups changed the flat table");
    assert!(
        !markdown.contains("**"),
        "a group header survived into the export"
    );
}

#[test]
fn an_unknown_view_type_degrades_to_a_table_on_both_surfaces() {
    // The view type is a documented open namespace that plugins own, so an
    // unrecognised one degrades rather than failing the whole render.
    for style in [RenderStyle::Flat, RenderStyle::Structured] {
        let markdown = render(&base(), &result("gallery"), style);
        assert!(
            markdown.starts_with('|'),
            "{style:?} did not fall back to a table"
        );
        assert!(markdown.contains(ALPHA));
    }
}

#[test]
fn flat_centres_cells_and_the_pad_is_load_bearing() {
    let markdown = render(&base(), &result("table"), RenderStyle::Flat);
    // Centring puts a pad BEFORE the first cell's text, so two or more spaces
    // separate the pipe from "Alpha". Left alignment would leave exactly one --
    // which is why the exact string above is the real assertion and this is only
    // here to name what is being protected.
    let alpha_line = markdown.lines().nth(3).expect("the Alpha row");
    assert!(
        alpha_line.starts_with("|   Alpha"),
        "the pad before Alpha is missing: {alpha_line:?}"
    );
}

// ---------------------------------------------------------------------------
// Structured: the Projection surface
// ---------------------------------------------------------------------------

#[test]
fn structured_keeps_group_headers() {
    let markdown = render(
        &base(),
        &grouped("table", Some(groups())),
        RenderStyle::Structured,
    );
    assert_eq!(markdown, STRUCTURED_GROUPED);
    assert!(markdown.contains("**1 – high**"));
    assert!(markdown.contains("**2 – normal**"));
}

#[test]
fn structured_renders_a_list_view_as_a_list() {
    // The nested line uses the same display label the table header would.
    let expected = "- Beta\n  - status: active\n- Alpha\n  - status: done";
    for view_type in ["list", "map"] {
        let markdown = render(&base(), &result(view_type), RenderStyle::Structured);
        assert_eq!(markdown, expected, "{view_type} is not a list");
        assert!(markdown.contains("- Alpha"));
        assert!(markdown.contains("status: done"));
    }
}

#[test]
fn structured_renders_a_grouped_list_as_a_list() {
    let markdown = render(
        &base(),
        &grouped("list", Some(groups())),
        RenderStyle::Structured,
    );
    assert_eq!(markdown, STRUCTURED_GROUPED_LIST);
}

#[test]
fn structured_renders_cards_kanban_and_their_aliases_as_tables() {
    for view_type in ["cards", "kanban", "board", "table"] {
        let markdown = render(&base(), &result(view_type), RenderStyle::Structured);
        assert_eq!(markdown, STRUCTURED_TABLE, "{view_type} is not a table");
    }
}

#[test]
fn structured_left_aligns_cells_instead_of_centring_them() {
    let markdown = render(&base(), &result("table"), RenderStyle::Structured);
    assert_eq!(markdown, STRUCTURED_TABLE);
    // No leading pad before the first cell's text: `| Alpha` and nothing more.
    assert!(
        markdown
            .lines()
            .nth(3)
            .expect("the Alpha row")
            .starts_with("| Alpha")
    );
}

#[test]
fn an_empty_order_renders_no_columns_at_all() {
    // An `order` of zero columns is NOT the same as no `order` at all.
    // Obsidian's accessor is `this.order || ["file.name"]`, and the `||` fires
    // only for an ABSENT `order` -- an empty array is TRUTHY in JavaScript, so
    // `getOrder()` answers `[]` and the view has no columns.
    //
    // A list with no columns has no primary column to bullet on, so the rows
    // are bare bullets.
    let mut result = result("list");
    result.view.order = Some(Vec::new());
    assert_eq!(render(&base(), &result, RenderStyle::Structured), "-\n-");
}

#[test]
fn a_missing_order_falls_back_to_file_name() {
    // The case the fallback exists for: an ABSENT `order` shows `file.name`
    // alone, so there is always a primary column for a list to bullet on.
    let mut result = result("list");
    result.view.order = None;
    assert_eq!(
        render(&base(), &result, RenderStyle::Structured),
        "- Beta\n- Alpha"
    );
}

#[test]
fn a_blank_primary_cell_renders_as_untitled() {
    let mut result = result("list");
    std::sync::Arc::make_mut(&mut result.rows[0].values).remove("file.name");
    assert!(render(&base(), &result, RenderStyle::Structured).starts_with("- (untitled)"));
}

// ---------------------------------------------------------------------------
// Summaries
// ---------------------------------------------------------------------------

#[test]
fn the_footer_aligns_with_the_table_it_summarises() {
    // This was a real bug: the footer was measured on its own, came out narrower
    // than the table, and squeezed itself into the columns above. It has to be
    // measured together with the rows.
    let result = summarised("table", &[("note.status", "Unique")]);
    let markdown = render(&base(), &result, RenderStyle::Structured);
    assert_eq!(markdown, SUMMARISED_TABLE);

    let header_width = markdown.lines().next().expect("a header").chars().count();
    for line in markdown.lines().filter(|line| !line.is_empty()) {
        assert_eq!(
            line.chars().count(),
            header_width,
            "a line is out of alignment: {line:?}"
        );
    }
}

#[test]
fn every_numeric_builtin_reduces_the_column() {
    // 1, 2, 4 over three rows plus one `null`, which is absent rather than zero.
    let rows = vec![
        numeric_row("A.md", Some(1.0)),
        numeric_row("B.md", Some(2.0)),
        numeric_row("C.md", Some(4.0)),
        numeric_row("D.md", None),
    ];
    // The built-ins are expressions over `values` with the null INCLUDED:
    // `Average` divides by all four rows (7/4), `Empty` counts the null row,
    // `Unique` keeps it as a value, and `Count` — our extension — counts rows.
    // `Stddev` is the expression's `round(2)`, so 1.247… reads as 1.25.
    let expected = [
        ("Average", "| 1.75 |"),
        ("Sum", "| 7   |"),
        ("Min", "| 1   |"),
        ("Max", "| 4   |"),
        ("Range", "| 3   |"),
        ("Median", "| 2   |"),
        ("Stddev", "| 1.25 |"),
        ("Unique", "| 4   |"),
        ("Filled", "| 3   |"),
        ("Empty", "| 1   |"),
        ("Count", "| 4   |"),
    ];
    let base = base();
    for (spec, line) in expected {
        let result = with_rows("table", &["note.n"], rows.clone());
        let result = summarised_onto(result, &[("note.n", spec)]);
        let markdown = render(&base, &result, RenderStyle::Structured);
        assert_eq!(summary_line(&markdown), line, "{spec} summarised wrongly");
    }
}

#[test]
fn booleans_and_dates_summarise_on_their_own_terms() {
    // A date is not a number -- `Number("2024-12-20")` is `NaN` -- so every
    // numeric summary of a date column is blank, and `Earliest`/`Latest` are the
    // two that read the instant rather than the rendered text.
    let day = |month: u32, day: u32| {
        let instant = Utc
            .with_ymd_and_hms(2024, month, day, 0, 0, 0)
            .single()
            .expect("a date in range has one instant in UTC");
        BasesValue::Date(BasesDate::from_millis(instant.timestamp_millis()))
    };
    let row = |path: &str, checked: Option<bool>, due: Option<BasesValue>| {
        let mut values = BTreeMap::new();
        values.insert(
            "note.flag".to_string(),
            checked.map_or(BasesValue::Null, BasesValue::Bool),
        );
        values.insert("note.due".to_string(), due.unwrap_or(BasesValue::Null));
        ResolvedRow {
            path: path.to_string(),
            formula: std::sync::Arc::new(BTreeMap::new()),
            values: std::sync::Arc::new(values),
        }
    };
    let rows = vec![
        row("A.md", Some(true), Some(day(12, 20))),
        row("B.md", Some(false), Some(day(1, 3))),
        row("C.md", None, None),
    ];
    // A date CELL renders as a datetime with no offset suffix, where the
    // TypeScript's `DateValue` carried a `dateOnly` flag and rendered a bare
    // `YYYY-MM-DD`. `BasesDate` carries the same flag and a date-only value
    // still renders bare; these two were built from an INSTANT, so they keep
    // their time component. The Earliest SUMMARY is `values.earliest()`, which
    // always answers WITH a time, so the footer cell carries one too.
    let expected = r#"| flag  | due                 |
| ----- | ------------------- |
| true  | 2024-12-20T00:00:00 |
| false | 2024-01-03T00:00:00 |
|       |                     |

| flag  | due                 |
| ----- | ------------------- |
| 1     | 2024-01-03T00:00:00 |"#;

    let result = with_rows("table", &["note.flag", "note.due"], rows.clone());
    let result = summarised_onto(
        result,
        &[("note.due", "Earliest"), ("note.flag", "Checked")],
    );
    assert_eq!(render(&base(), &result, RenderStyle::Structured), expected);

    for (column, spec, cell) in [
        ("note.flag", "Checked", "| 1     |                     |"),
        ("note.flag", "Unchecked", "| 1     |                     |"),
        ("note.flag", "Filled", "| 2     |                     |"),
        // `Empty` counts over EVERY row now, so the row with no flag counts.
        ("note.flag", "Empty", "| 1     |                     |"),
        ("note.due", "Earliest", "|       | 2024-01-03T00:00:00 |"),
        ("note.due", "Latest", "|       | 2024-12-20T00:00:00 |"),
        // A date Range is `(values.latest() - values.earliest())`: a duration,
        // shown as Obsidian shows one — 352 days humanises to "a year".
        ("note.due", "Range", "|       | a year              |"),
    ] {
        let result = with_rows("table", &["note.flag", "note.due"], rows.clone());
        let result = summarised_onto(result, &[(column, spec)]);
        assert_eq!(
            summary_line(&render(&base(), &result, RenderStyle::Structured)),
            cell,
            "{spec}"
        );
    }
}

#[test]
fn earliest_and_latest_are_implemented_not_merely_advertised() {
    // Both are named in the unsupported-summary error message, so they have to
    // actually resolve rather than reach that error.
    for spec in ["Earliest", "Latest"] {
        let result = summarised("table", &[("file.name", spec)]);
        assert!(
            render_markdown(&base(), &result, RenderStyle::Structured).is_ok(),
            "{spec}"
        );
    }
}

#[test]
fn an_unknown_summary_name_hard_errors() {
    let result = summarised("table", &[("note.status", "NotASummaryName")]);
    let error = render_markdown(&base(), &result, RenderStyle::Structured)
        .expect_err("an unknown summary is not a blank cell");
    assert!(
        error.message().contains("Average, Min, Max"),
        "the message must list the built-ins: {error}"
    );
    assert!(
        error
            .message()
            .contains("must be defined under the Base's `summaries:`"),
        "the message must say where a custom summary belongs: {error}"
    );
    assert_eq!(
        error.construct(),
        Some("NotASummaryName"),
        "the error must name the summary"
    );
}

#[test]
fn a_summary_for_a_column_the_view_does_not_render_is_inert() {
    // Summaries are keyed on the canonical ID, so `status` and `note.status` name
    // the same column -- and a key naming no rendered column is ignored.
    let result = summarised("table", &[("status", "Unique"), ("note.owner", "Count")]);
    assert_eq!(
        render(&base(), &result, RenderStyle::Structured),
        SUMMARISED_TABLE
    );
}

/// Rows holding one `note.x` column of the given values, nulls included.
///
/// Why nulls stay explicit: the whole point of these tests is that a summary
/// sees EVERY row's value, so dropping them here would test the old renderer.
fn rows_of(values: Vec<BasesValue>) -> Vec<ResolvedRow> {
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| ResolvedRow {
            path: format!("R{index}.md"),
            formula: BTreeMap::new().into(),
            values: BTreeMap::from([("note.x".to_string(), value)]).into(),
        })
        .collect()
}

/// The footer cell of a one-column render, trimmed of its pipes and padding.
///
/// Why trim: the table cases below are about WHICH cell a summary produces,
/// not about the padding around it, which the exact-string tests above pin.
fn single_summary_cell(markdown: &str) -> String {
    summary_line(markdown)
        .trim()
        .trim_matches('|')
        .trim()
        .to_string()
}

/// Render `values` under `spec` with `custom` as the Base's `summaries:`, and
/// read back the one footer cell.
///
/// Why a helper: the per-type table runs the same render thirty-odd times, and
/// spelling the result construction out in every row would bury the cases.
fn rendered_summary(
    custom: &[(&str, &str)],
    spec: &str,
    values: Vec<BasesValue>,
) -> Result<String, bases_mcp::error::BasesError> {
    let mut base = base();
    base.summaries = custom
        .iter()
        .map(|(name, expression)| (name.to_string(), expression.to_string()))
        .collect();
    let result = with_rows("table", &["note.x"], rows_of(values));
    let result = summarised_onto(result, &[("note.x", spec)]);
    let markdown = render_markdown(&base, &result, RenderStyle::Structured)?;
    Ok(single_summary_cell(&markdown))
}

#[test]
fn builtins_choose_their_expression_set_by_the_first_value_type() {
    // The table in brief B2, as data: numbers get the numeric expressions,
    // dates the date ones, booleans the checked counts, and anything else the
    // `any` ones — a name outside the chosen set is a blank cell, and a column
    // with no non-null value at all blanks even `Empty`.
    let day = |month: u32, day: u32| {
        let instant = Utc
            .with_ymd_and_hms(2024, month, day, 0, 0, 0)
            .single()
            .expect("a date in range has one instant in UTC");
        BasesValue::Date(BasesDate::from_millis(instant.timestamp_millis()))
    };
    let numbers = vec![
        BasesValue::Number(1.0),
        BasesValue::Number(2.0),
        BasesValue::Number(4.0),
        BasesValue::Null,
    ];
    let dates = vec![day(12, 20), day(1, 3), BasesValue::Null];
    let booleans = vec![
        BasesValue::Bool(true),
        BasesValue::Bool(false),
        BasesValue::Null,
    ];
    let texts = vec![
        BasesValue::String("b".to_string()),
        BasesValue::String("a".to_string()),
        BasesValue::Null,
    ];
    let all_null = vec![BasesValue::Null, BasesValue::Null];
    let cases = vec![
        (
            numbers,
            vec![
                ("Average", "1.75"),
                ("Sum", "7"),
                ("Min", "1"),
                ("Max", "4"),
                ("Range", "3"),
                ("Median", "2"),
                ("Stddev", "1.25"),
                ("Empty", "1"),
                ("Filled", "3"),
                ("Unique", "4"),
                ("Count", "4"),
                ("Checked", ""),
                ("Earliest", ""),
            ],
        ),
        (
            dates,
            vec![
                ("Earliest", "2024-01-03T00:00:00"),
                ("Latest", "2024-12-20T00:00:00"),
                ("Range", "a year"),
                ("Average", ""),
                ("Checked", ""),
                ("Empty", "1"),
                ("Filled", "2"),
                ("Unique", "3"),
                ("Count", "3"),
            ],
        ),
        (
            booleans,
            vec![
                ("Checked", "1"),
                ("Unchecked", "1"),
                ("Empty", "1"),
                ("Filled", "2"),
                ("Unique", "3"),
                ("Count", "3"),
                ("Average", ""),
                ("Earliest", ""),
            ],
        ),
        (
            texts,
            vec![
                ("Unique", "3"),
                ("Filled", "2"),
                ("Empty", "1"),
                ("Count", "3"),
                ("Average", ""),
                ("Checked", ""),
                ("Sum", ""),
            ],
        ),
        (
            all_null,
            vec![
                ("Average", ""),
                ("Empty", ""),
                ("Filled", ""),
                ("Unique", ""),
                ("Checked", ""),
                ("Count", "2"),
            ],
        ),
    ];
    for (values, expected) in cases {
        for (spec, cell) in expected {
            assert_eq!(
                rendered_summary(&[], spec, values.clone()).expect("the render resolves"),
                cell,
                "{spec} over {values:?}"
            );
        }
    }
}

#[test]
fn a_custom_summary_expression_reads_values_and_the_lambdas_inside_it() {
    // A custom summary is an expression over `values`, lambdas included: the
    // `value` a filter binds is the element being tested, as everywhere else.
    let custom = [
        ("Doubled", "values.sum() * 2"),
        ("Big", "values.filter(value > 2).length"),
        ("Host", "this.file.name"),
        ("Ns", "note.x"),
        ("Own", "file.name"),
    ];
    let values = vec![
        BasesValue::Number(1.0),
        BasesValue::Number(2.0),
        BasesValue::Number(4.0),
        BasesValue::Null,
    ];
    for (spec, cell) in [
        ("Doubled", "14"),
        ("Big", "1"),
        // Every identifier but `values` is null inside a summary: `this`, a
        // namespace and `file` alike answer blank rather than a host note.
        ("Host", ""),
        ("Ns", ""),
        ("Own", ""),
    ] {
        assert_eq!(
            rendered_summary(&custom, spec, values.clone()).expect("the render resolves"),
            cell,
            "{spec}"
        );
    }
    // A custom summary still runs on a column with no non-null value, where
    // every built-in blanks: it is the author's expression, not a chosen set.
    assert_eq!(
        rendered_summary(
            &[("Span", "values.length")],
            "Span",
            vec![BasesValue::Null, BasesValue::Null,]
        )
        .expect("the render resolves"),
        "2"
    );
}

#[test]
fn a_base_summary_overrides_a_builtin_of_the_same_name() {
    // The Base-level `summaries:` entry is looked up FIRST, so an author can
    // redefine `Sum` — and, by the same lookup, our own `Count`.
    let values = vec![BasesValue::Number(1.0), BasesValue::Null];
    assert_eq!(
        rendered_summary(&[("Sum", "42")], "Sum", values.clone()).expect("resolves"),
        "42"
    );
    assert_eq!(
        rendered_summary(&[("Count", "99")], "Count", values).expect("resolves"),
        "99"
    );
}

#[test]
fn a_custom_summary_runs_once_per_group_over_that_groups_values() {
    // Grouped tables summarise per group: each footer counts its own group's
    // rows, not the whole view's, which would answer 2 in both footers.
    let mut base = base();
    base.summaries
        .insert("GroupCount".to_string(), "values.length".to_string());
    let mut result = grouped("table", Some(groups()));
    result.view.summaries = Some(BTreeMap::from([(
        "note.status".to_string(),
        "GroupCount".to_string(),
    )]));
    let markdown = render(&base, &result, RenderStyle::Structured);
    assert_eq!(
        markdown.matches("| 1      |").count(),
        2,
        "one footer per group, each counting one row: {markdown}"
    );
}

#[test]
fn a_custom_summary_that_fails_hard_errors_naming_the_summary() {
    // Parse and evaluation failures name the summary as the construct, so the
    // author is pointed at the entry in their Base that is broken (D4).
    let values = vec![BasesValue::Number(1.0)];
    for (name, expression) in [("Boom", "values.nope()"), ("Broken", "values.")] {
        let error = rendered_summary(&[(name, expression)], name, values.clone())
            .expect_err("a failing custom summary is not a blank cell");
        assert_eq!(error.construct(), Some(name), "{expression}");
    }
    // The flat style never evaluates summaries, so even a failing one renders.
    let mut base = base();
    base.summaries
        .insert("Boom".to_string(), "values.nope()".to_string());
    let result = summarised("table", &[("file.name", "Boom")]);
    assert!(
        render_markdown(&base, &result, RenderStyle::Flat).is_ok(),
        "flat must not evaluate summaries"
    );
}

// ---------------------------------------------------------------------------
// Column headers
// ---------------------------------------------------------------------------

#[test]
fn headers_use_obsidians_display_labels_not_property_ids() {
    let base = labelled(&[("note.status", "Status")]);
    let markdown = render(&base, &result("table"), RenderStyle::Flat);
    assert_eq!(
        markdown,
        r#"| file name | Status |
| --------- | ------ |
|   Beta    | active |
|   Alpha   |  done  |"#
    );
    // Not `File Name`, and not the Property ID.
    assert!(!markdown.contains("File Name"));
    assert!(!markdown.contains("note.status"));
}

#[test]
fn a_bare_display_name_key_is_dead_config() {
    // Obsidian matches a configured `displayName` on the CANONICAL spelling only.
    // A base keyed as `properties: {status: ...}` is ignored, not treated as a
    // fallback -- probed on Obsidian 1.13.7, and fatal to the parity suite.
    let base = labelled(&[("status", "Ignored")]);
    assert_eq!(
        render(&base, &result("table"), RenderStyle::Flat),
        FLAT_TABLE
    );
}

#[test]
fn an_unordered_view_lists_only_the_file_name() {
    let base = BaseFile {
        properties: BTreeMap::from([
            ("note.status".to_string(), PropertyConfig::default()),
            ("note.owner".to_string(), PropertyConfig::default()),
        ]),
        ..base()
    };
    let mut result = result("table");
    result.view.order = None;
    // A property the Base DECLARES is not a column unless the view ORDERS it.
    // Obsidian's accessor is `this.order || ["file.name"]` -- one column, and
    // not the declarations. A renderer that invented columns from the
    // declarations would show properties Obsidian never emits.
    assert_eq!(
        render(&base, &result, RenderStyle::Flat),
        r#"| file name |
| --------- |
|   Beta    |
|   Alpha   |"#
    );
}

#[test]
fn render_columns_canonicalises_the_property_id() {
    let base = labelled(&[("note.status", "Status")]);
    let columns = render_columns(&base, &view("table"));
    assert_eq!(
        columns
            .iter()
            .map(|c| (c.id.as_str(), c.header.as_str()))
            .collect::<Vec<_>>(),
        [("file.name", "file name"), ("note.status", "Status")]
    );
}

// ---------------------------------------------------------------------------
// Display width
// ---------------------------------------------------------------------------

#[test]
fn east_asian_characters_and_emoji_are_two_columns_and_marks_are_none() {
    for (text, width) in [
        ("", 0),
        ("abc", 3),
        ("日本語", 6),
        ("한글", 4),
        ("ファイル", 8),
        ("🎉", 2),
        // The ZWJ is zero and each half is wide, so the whole sequence is four.
        ("👩‍💻", 4),
        // `e` plus a combining acute, plus the base glyph: one column.
        ("é", 1),
        // A variation selector is zero, so a text-presentation emoji is one.
        ("a️", 1),
        ("‑‐", 2),
        ("α", 1),
    ] {
        assert_eq!(display_width(text), width, "{text:?}");
    }
}

#[test]
fn a_wide_cell_widens_its_column_by_its_rendered_width() {
    // Width, not character count: the CJK title is three characters and six
    // columns, so the whole table has to be six columns wide or it will not line
    // up in a reader's terminal.
    let mut wide = row("W.md", "日本語", "active");
    std::sync::Arc::make_mut(&mut wide.values)
        .insert("file.name".into(), BasesValue::String("日本語".into()));
    let result = with_rows("table", &["file.name", "note.status"], vec![wide]);
    let markdown = render(&base(), &result, RenderStyle::Flat);
    assert_eq!(
        markdown,
        r#"| file name | status |
| --------- | ------ |
|  日本語   | active |"#
    );
}

// ---------------------------------------------------------------------------
// The fence, and the note parser that has to recognise it
// ---------------------------------------------------------------------------

#[test]
fn the_renderer_emits_the_language_the_note_parser_reads() {
    // These two spellings live in different modules on purpose -- the parser
    // cannot import the renderer, which depends on it -- so this is the only
    // thing keeping them together.
    assert_eq!(RENDER_FENCE, RENDER_FENCE_LANG);
    assert_ne!(
        RENDER_FENCE, "base",
        "a rendered fence must never look live"
    );
}

#[test]
fn provenance_round_trips_through_the_info_string() {
    let provenance = FenceProvenance::new()
        .with_path("Tickets.base")
        .with_view("All")
        .with_context("Projects/SomeProject.md")
        .with_rows(3);
    let info = fence_info(&provenance);

    assert_eq!(
        info,
        r#"base-rendered path="Tickets.base" view="All" context="Projects/SomeProject.md" rows="3""#
    );
    assert_eq!(parse_fence_info(&info), Some(provenance));
    assert_eq!(
        parse_fence_info("base view=\"All\""),
        None,
        "a live fence is not provenance"
    );
    assert_eq!(
        parse_fence_info("base"),
        None,
        "a live fence is not provenance"
    );
    assert_eq!(
        parse_fence_info("ts"),
        None,
        "an ordinary code fence is not provenance"
    );
    assert_eq!(parse_fence_info(""), None);
    // A row count nobody can read is dropped rather than recorded as zero.
    assert_eq!(
        parse_fence_info(r#"base-rendered rows="many""#),
        Some(FenceProvenance::new()),
        "an unreadable row count is no row count"
    );
}

#[test]
fn a_quoted_attribute_cannot_break_out_of_its_own_string() {
    // The info string is a whole line of markdown, so a note path carrying a
    // quote or a backslash has to be escaped or the fence ends early and the rest
    // of the path becomes body text.
    let provenance = FenceProvenance::new().with_path("a\"b\\c.base");
    let info = fence_info(&provenance);
    assert_eq!(info, r#"base-rendered path="a\"b\\c.base""#);
    // The path is what pairs the fence with its region again, so it has to come
    // back whole.
    assert_eq!(parse_fence_info(&info), Some(provenance));
    // A path with no quote in it round-trips exactly.
    let plain = FenceProvenance::new()
        .with_path("a b/c.base")
        .with_view("All");
    assert_eq!(parse_fence_info(&fence_info(&plain)), Some(plain));
}

#[test]
fn a_wrapped_body_loses_only_its_trailing_newlines() {
    let region = wrap_in_fence(
        "| a |\n| b |\n\n\n",
        &FenceProvenance::new().with_path("T.base"),
    );
    assert_eq!(
        region.text,
        "```base-rendered path=\"T.base\"\n| a |\n| b |\n```"
    );
    assert_eq!(region.provenance.path.as_deref(), Some("T.base"));
}

// ---------------------------------------------------------------------------
// Reconciling a Projection
// ---------------------------------------------------------------------------

/// A host note with one embedded base, as `test/vault` has.
const HOST: &str = "---\nstatus: active\n---\n\n## Tickets\n\n![[Tickets.base]]\n";

/// What `get_note` returns for [`HOST`]: the embed rendered into a fence.
const PROJECTION: &str = concat!(
    "---\n",
    "status: active\n",
    "---\n",
    "\n",
    "## Tickets\n",
    "\n",
    "```base-rendered path=\"Tickets.base\"\n",
    "| file name |\n",
    "| --- |\n",
    "| Fix login redirect |\n",
    "```\n",
);

#[test]
fn a_base_rendered_fence_is_a_base_region_not_prose() {
    let note = parse_note_with_embeds("Host.md", PROJECTION);
    let regions = base_regions(&note);
    assert_eq!(regions.len(), 1);
    let prose: String = note
        .segments
        .iter()
        .filter(|s| !is_base_region(s))
        .map(|s| s.raw())
        .collect();
    assert!(
        !prose.contains("base-rendered"),
        "the fence leaked into prose: {prose}"
    );
}

#[test]
fn the_fence_keeps_the_base_path_and_view_from_its_info_string() {
    let note = parse_note_with_embeds("Host.md", PROJECTION);
    let region = &base_regions(&note)[0];

    assert_eq!(region.base_path.as_deref(), Some("Tickets.base"));
    assert_eq!(region.view_name, None, "no view was pinned");
    assert!(region.rendered);
    // A rendered fence carries no YAML, so it can never be mistaken for live.
    assert_eq!(region.yaml, None);
}

#[test]
fn the_rendered_fence_is_replaced_by_the_live_region_not_written_to_disk() {
    let result = reconcile_note("Host.md", HOST, PROJECTION);

    assert!(
        !result.text.contains("base-rendered"),
        "the fence reached disk: {}",
        result.text
    );
    assert!(
        !result.text.contains("Fix login redirect"),
        "rendered rows reached disk"
    );
    assert!(result.text.contains("![[Tickets.base]]"));
}

#[test]
fn an_untouched_round_trip_reports_no_refusal() {
    // Round-tripping a Projection is the DESIGNED flow. Reporting a refusal here
    // would mark the happy path `partial-with-errors` and train an agent to
    // ignore refusals, which costs more than it buys.
    let result = reconcile_note("Host.md", HOST, PROJECTION);

    assert_eq!(result.refused, Vec::new());
    assert!(!result.removed_region);
    // The strongest form of the invariant: read, write back, nothing moved.
    assert_eq!(result.text, HOST);
}

#[test]
fn prose_edits_around_the_region_still_apply() {
    let edited = PROJECTION.replace("## Tickets", "## Tickets (edited)");
    let result = reconcile_note("Host.md", HOST, &edited);

    assert!(result.text.contains("## Tickets (edited)"));
    assert!(result.text.contains("![[Tickets.base]]"));
    assert!(!result.text.contains("base-rendered"));
    assert_eq!(result.refused, Vec::new());
}

#[test]
fn an_agent_editing_the_rendered_rows_cannot_change_the_region() {
    let edited = PROJECTION.replace(
        "| Fix login redirect |",
        "| Fix login redirect |\n| Sneaky row |",
    );
    let result = reconcile_note("Host.md", HOST, &edited);

    assert_eq!(result.text, HOST);
    // Silence here too: a tampered rendered fence is indistinguishable from an
    // untouched one, and the live region is restored either way.
    assert_eq!(result.refused, Vec::new());
}

#[test]
fn a_rendered_fence_is_matched_by_base_path_not_by_position() {
    // The note has the region first; the Projection reorders it behind some
    // prose. Position matching would pair it with nothing and restore wrongly.
    let reordered = concat!(
        "---\n",
        "status: active\n",
        "---\n",
        "\n",
        "## Tickets\n",
        "\n",
        "intro prose\n",
        "\n",
        "```base-rendered path=\"Tickets.base\"\n",
        "| file name |\n",
        "```\n",
        "\n",
    );
    let result = reconcile_note("Host.md", HOST, reordered);

    assert!(result.text.contains("intro prose"));
    assert!(result.text.contains("![[Tickets.base]]"));
    assert!(!result.text.contains("base-rendered"));
    assert_eq!(result.refused, Vec::new());
}

#[test]
fn an_original_region_is_claimed_once_so_a_duplication_cannot_swap_them() {
    // The path pass has to consume each original as it pairs it. Without that,
    // two rendered fences naming the same Base would both restore the SAME
    // original, and `One` would be lost from the note entirely.
    let original = "---\n---\n\n![[One.base]]\n\n![[Two.base]]\n";
    let fence = |path: &str| format!("```base-rendered path=\"{path}\"\nrows\n```\n");
    let edited = format!("---\n---\n\n{}{}\n", fence("Two.base"), fence("Two.base"));
    let result = reconcile_note("Host.md", original, &edited);

    assert_eq!(
        result.text.matches("![[Two.base]]").count(),
        1,
        "the duplicate was not dropped: {}",
        result.text
    );
    assert!(
        result.text.contains("![[One.base]]"),
        "the unclaimed original was lost"
    );
    assert!(result.removed_region);
    let reasons: Vec<&str> = result.refused.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(
        reasons,
        [
            "A new base region was inserted.",
            "The base region was removed."
        ]
    );
}

#[test]
fn deleting_a_region_is_still_refused_loudly() {
    let result = reconcile_note("Host.md", HOST, &HOST.replace("![[Tickets.base]]\n", ""));

    assert!(result.removed_region);
    assert!(
        result.text.contains("![[Tickets.base]]"),
        "the embed was not restored"
    );
    assert_eq!(result.refused.len(), 1);
    let refusal = &result.refused[0];
    assert_eq!(refusal.reason, "The base region was removed.");
    assert_eq!(refusal.base_path.as_deref(), Some("Tickets.base"));
}

#[test]
fn an_added_region_is_dropped_and_reported() {
    let edited = format!("{HOST}\n![[Intruder.base]]\n");
    let result = reconcile_note("Host.md", HOST, &edited);

    assert!(
        !result.text.contains("Intruder"),
        "an added region reached disk"
    );
    assert_eq!(result.refused.len(), 1);
    assert_eq!(result.refused[0].reason, "A new base region was inserted.");
    assert_eq!(
        result.refused[0].base_path.as_deref(),
        Some("Intruder.base")
    );
}

#[test]
fn editing_a_live_fence_is_restored_and_refused_loudly() {
    // A live ```base fence is the one shape whose bytes an agent COULD have
    // edited meaningfully, and it is restored with the loud refusal.
    let original = "---\n---\n\n```base\nviews: []\n```\n";
    let edited = "---\n---\n\n```base\nviews:\n  - type: table\n```\n";
    let result = reconcile_note("Host.md", original, edited);

    assert_eq!(result.text, original);
    assert_eq!(result.refused.len(), 1);
    assert_eq!(
        result.refused[0].reason,
        "The rendered base region was modified."
    );
    assert_eq!(
        result.refused[0].base_path, None,
        "an inline fence has no Base file to name"
    );
}

#[test]
fn every_refusal_explains_where_rows_come_from() {
    // The guidance has to be actionable: an agent told only "no" will try again
    // the same way.
    let added = reconcile_note("Host.md", HOST, &format!("{HOST}\n![[Intruder.base]]\n"));
    assert!(
        added.refused[0].guidance.contains(".base file itself"),
        "{:?}",
        added.refused[0]
    );

    let original = "---\n---\n\n```base\nviews: []\n```\n";
    let tampered = reconcile_note("Host.md", original, "---\n---\n\n```base\nviews:\n```\n");
    assert!(
        tampered.refused[0]
            .guidance
            .contains("come from notes, not from the base file"),
        "{:?}",
        tampered.refused[0]
    );

    let deleted = reconcile_note("Host.md", HOST, &HOST.replace("![[Tickets.base]]\n", ""));
    assert!(
        deleted.refused[0]
            .guidance
            .contains("never removed by a note edit")
    );
}

// ---------------------------------------------------------------------------
// Building a Projection
// ---------------------------------------------------------------------------

#[test]
fn project_substitutes_every_region_and_leaves_the_prose_alone() {
    let note = parse_note_with_embeds("Host.md", HOST);
    let seen: Vec<(Option<String>, Option<String>, bool)> = base_regions(&note)
        .iter()
        .map(|r| (r.base_path.clone(), r.view_name.clone(), r.yaml.is_some()))
        .collect();
    assert_eq!(seen, [(Some("Tickets.base".to_string()), None, false)]);

    let rendered = project(&note, |region| {
        wrap_in_fence(
            "| rendered |",
            &FenceProvenance::new().with_path(region.base_path.clone().unwrap_or_default()),
        )
        .text
    });
    assert_eq!(
        rendered,
        "---\nstatus: active\n---\n\n## Tickets\n\n```base-rendered path=\"Tickets.base\"\n| rendered |\n<!-- end of rows -->\n```\n"
    );
}

#[test]
fn base_regions_are_indexed_in_document_order() {
    let text = "---\n---\n\n![[A.base]]\n\n![[B.base#Pinned]]\n\n```base\nviews: []\n```\n";
    let note = parse_note_with_embeds("Host.md", text);
    let regions = base_regions(&note);

    assert_eq!(regions.len(), 3);
    assert_eq!(
        regions
            .iter()
            .map(|r| (
                r.index,
                r.base_path.as_deref(),
                r.view_name.as_deref(),
                r.rendered
            ))
            .collect::<Vec<_>>(),
        [
            (0, Some("A.base"), None, false),
            (1, Some("B.base"), Some("Pinned"), false),
            (2, None, None, false),
        ]
    );
    // Every region spans real bytes, which is what makes restoring it exact.
    for region in &regions {
        assert!(
            region.end > region.start,
            "region {} is empty",
            region.index
        );
    }
}

// ---------------------------------------------------------------------------
// The testing vault
// ---------------------------------------------------------------------------

/// A path inside the testing vault, which is read and never written.
fn vault_file(name: &str) -> String {
    fs::read_to_string(Path::new("test/vault").join(name)).expect("the testing vault is readable")
}

/// `Root Project.md` as `get_note` renders it: an embed AND an inline ```base
/// fence, each replaced by a provenance fence.
///
/// This is the case that makes the reconciler's pairing rule load-bearing. The
/// inline fence records no `path=`, because an inline base has no `.base` file,
/// so it can only be paired by position and pinned view. Without that rule the
/// second region pairs with nothing, is reported as inserted, and the live fence
/// is reported as removed -- on a clean round-trip.
const VAULT_PROJECTION: &str = r#"---
tags:
  - business-idea
  - project
type:
  - "[[Geschäftsidee]]"
categories:
  - "[[Projects]]"
status: active
priority: high
description: Eine Projektnotiz direkt im Vault-Root, ohne Ordner.
---

## Tickets

A root-level host note. `file.folder` is `"/"` here, not the empty string —
Obsidian reports the vault root that way — and `this.file.name` resolves to
`Root Project.md`, so the embedded base must scope itself to this note just like
the two hosts under `Projects/` do.

```base-rendered path="Tickets.base" context="Root Project.md"
| file name | priority |
| --- | --- |
| Root Ticket | 1 – high |
<!-- end of rows -->
```

## Inline

The same scoping, expressed with an inline fence instead of an embed. Obsidian
binds `this` to the containing note, so this resolves identically.

```base-rendered context="Root Project.md"
- Root Ticket
  - status: active
<!-- end of rows -->
```
"#;

/// Rebuild the Projection of a vault host note, using the renderer as the
/// caller would: one provenance fence per region.
fn project_vault_host(path: &str, original: &str) -> String {
    let note = parse_note_with_embeds(path, original);
    project(&note, |region| {
        let provenance = match &region.base_path {
            Some(base_path) => FenceProvenance::new()
                .with_path(base_path)
                .with_context(path),
            // An inline base has no file to name, so the fence carries the host
            // note alone -- and that is what makes it hard to pair.
            None => FenceProvenance::new().with_context(path),
        };
        wrap_in_fence(
            match region.yaml.is_some() {
                true => "- Root Ticket\n  - status: active",
                false => "| file name | priority |\n| --- | --- |\n| Root Ticket | 1 – high |\n",
            },
            &provenance,
        )
        .text
    })
}

#[test]
fn a_host_note_with_an_embed_and_an_inline_base_reconciles_byte_identically() {
    let original = vault_file("Root Project.md");
    let projection = project_vault_host("Root Project.md", &original);
    assert_eq!(
        projection, VAULT_PROJECTION,
        "the Projection drifted from `get_note`"
    );

    let result = reconcile_note("Root Project.md", &original, &projection);
    assert_eq!(
        result.refused,
        Vec::new(),
        "a clean round-trip refused something"
    );
    assert!(
        !result.removed_region,
        "a clean round-trip removed a region"
    );
    // Byte for byte, umlauts and all -- the note never came off disk.
    assert_eq!(result.text, original);
}

#[test]
fn a_edited_inline_region_in_a_vault_host_cannot_reach_disk() {
    let original = vault_file("Root Project.md");
    let edited = project_vault_host("Root Project.md", &original)
        .replace("- Root Ticket\n  - status: active", "- Sneaky row");

    let result = reconcile_note("Root Project.md", &original, &edited);
    assert_eq!(result.text, original);
    assert_eq!(
        result.refused,
        Vec::new(),
        "a rendered fence is replaced silently"
    );
}

#[test]
fn a_tampered_projection_of_every_vault_host_still_round_trips() {
    // Whatever an agent does to the rendered rows, the live regions come back
    // exactly as they were.
    for path in vault_notes() {
        let (name, original) = path;
        let edited = project_vault_host(&name, &original)
            .replace("| Root Ticket", "| Sneaky row\n| Root Ticket");
        let result = reconcile_note(&name, &original, &edited);

        assert_eq!(result.text, original, "{name} did not round-trip");
        assert!(
            !result.text.contains("base-rendered"),
            "{name} leaked a fence to disk"
        );
        assert!(
            !result.text.contains("Sneaky"),
            "{name} kept a rendered row"
        );
    }
}

#[test]
fn the_testing_vault_is_the_fixture_the_renderer_is_written_against() {
    // `AllNotes.base` is the parity oracle: three views spanning all three
    // structured layouts, and summaries that exist only to prove the two
    // surfaces diverge on purpose.
    let all_notes = vault_file("AllNotes.base");
    assert!(all_notes.contains("name: All"), "the table view moved");
    assert!(
        all_notes.contains("name: ByPriority"),
        "the cards view moved"
    );
    assert!(all_notes.contains("name: AsList"), "the list view moved");
    assert!(
        all_notes.contains("groupBy:"),
        "the groupBy view lost its grouping"
    );
    assert!(
        all_notes.contains("note.status: Unique"),
        "the summary fixture moved"
    );

    // `Tickets.base` is the divergence: it scopes itself with `this`. Its view
    // level also carries plugin keys, including a `\x1f`-joined composite, which
    // must survive parsing verbatim.
    let tickets = vault_file("Tickets.base");
    assert!(
        tickets.contains("link(this.file.name)"),
        "the `this` scoping moved"
    );
    assert!(
        tickets.contains("file.tasks"),
        "the `file.tasks` extension moved"
    );
    // Written escaped in the YAML and decoded by the parser, so the file on disk
    // carries the spelling rather than a raw control byte.
    assert!(
        tickets.contains(r"formula.priority_display\x1fnote.type"),
        "the composite plugin key moved"
    );
    assert!(tickets.contains("cardOrders:"), "the plugin keys moved");
}

/// Every `.md` file in the testing vault, read-only.
fn vault_notes() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .expect("the testing vault is readable")
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                walk(&entry, out);
            } else if entry.extension().is_some_and(|ext| ext == "md") {
                out.push(entry);
            }
        }
    }

    let mut files = Vec::new();
    walk(Path::new("test/vault"), &mut files);
    assert!(
        files.len() >= 7,
        "expected the testing vault's notes, found {}",
        files.len()
    );
    files
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("a note is valid UTF-8");
            (path.to_string_lossy().replace('\\', "/"), text)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Helpers that keep the fixture declarations readable
// ---------------------------------------------------------------------------

/// A Base whose `properties` map is the given `ID -> displayName` pairs.
fn labelled(properties: &[(&str, &str)]) -> BaseFile {
    BaseFile {
        properties: properties
            .iter()
            .map(|(id, display_name)| {
                (
                    id.to_string(),
                    PropertyConfig {
                        display_name: Some(display_name.to_string()),
                        extra: Mapping::new(),
                    },
                )
            })
            .collect(),
        ..base()
    }
}

/// Attach summaries to a result built by [`with_rows`].
fn summarised_onto(mut result: QueryResult, summaries: &[(&str, &str)]) -> QueryResult {
    result.view.summaries = Some(
        summaries
            .iter()
            .map(|(id, spec)| (id.to_string(), spec.to_string()))
            .collect(),
    );
    result
}

/// A restore must not corrupt the agent's prose.
///
/// Regression. The insertion point for a deleted region was a byte offset taken
/// from the ORIGINAL text and then indexed into the EDITED text. Once the agent
/// had added or removed anything above the region, that offset pointed at an
/// arbitrary character — routinely the middle of a sentence it had just written,
/// with the embed spliced in between the halves.
///
/// Anchoring on the other regions' positions rather than on an offset is what
/// fixes it, and the assertion has to be about the prose rather than merely that
/// the embed is present, which is all the existing test checked.
#[test]
fn a_restore_does_not_split_a_sentence_the_agent_just_wrote() {
    let original = "# Host\n\nIntro line.\n\n![[T.base]]\n\nTrailing prose.\n";
    // The agent deletes the region and writes a long new paragraph above it, so
    // every byte after the deletion point shifts.
    let edited = "# Host\n\nIntro line.\n\nA brand new paragraph inserted by the agent, \
long enough to shift every byte\n\nTrailing prose.\n";

    let result = reconcile_note("Host.md", original, edited);

    assert!(result.removed_region);
    assert!(
        result.text.contains("![[T.base]]"),
        "the embed was not restored"
    );
    assert!(
        !result
            .text
            .contains("shift every byte\n![[T.base]]\n offset"),
        "the embed was spliced into the middle of the sentence"
    );
    for phrase in [
        "A brand new paragraph inserted by the agent, long enough to shift every byte",
        "Intro line.",
        "Trailing prose.",
    ] {
        assert!(
            result.text.contains(phrase),
            "the agent's prose lost a line: {phrase:?}\n---\n{}",
            result.text
        );
    }
    // The embed sits between the prose blocks, as a whole line.
    let embed_line = result
        .text
        .lines()
        .position(|line| line == "![[T.base]]")
        .expect("the embed is on its own line");
    let intro_line = result
        .text
        .lines()
        .position(|line| line.starts_with("A brand new paragraph"))
        .expect("the new paragraph survives");
    assert!(
        embed_line > intro_line,
        "the embed must not land above the prose the agent wrote"
    );
}

/// Two deleted regions, restored in their original order and not stacked together.
#[test]
fn two_deleted_regions_keep_their_order() {
    let original = "# Host\n\nA\n\n![[One.base]]\n\nMiddle prose.\n\n![[Two.base]]\n\nEnd prose.\n";
    let edited = "# Host\n\nA\n\nOne short new line.\n\nMiddle prose.\n\nEnd prose.\n";

    let result = reconcile_note("Host.md", original, edited);

    assert!(result.removed_region);
    assert_eq!(result.refused.len(), 2);
    assert!(result.text.contains("![[One.base]]"));
    assert!(result.text.contains("![[Two.base]]"));
    let one = result.text.find("![[One.base]]").expect("restored");
    let two = result.text.find("![[Two.base]]").expect("restored");
    assert!(one < two, "the regions came back in the wrong order");
    assert!(
        result.text.contains("One short new line."),
        "the agent's edit was lost"
    );
}

/// A note that is nothing but a deleted region still round-trips.
#[test]
fn a_region_only_note_still_round_trips() {
    let original = "![[Only.base]]\n";
    let result = reconcile_note("Host.md", original, "");

    assert!(result.removed_region);
    assert_eq!(result.text, "![[Only.base]]\n");
}

/// **No prose is ever lost**, from a Host note in either line ending.
///
/// The project's hard constraint, asserted once over both endings. This is
/// deliberately the only restore test left, and it is deliberately not a shape
/// assertion: every `\\r` count and every lone-`\\n` count that used to sit here
/// described a corruption we had already found, each in one direction only, and
/// `\\r\\r\\n` walked straight through both of them. A word-by-word check over the
/// line ending is the version that cannot be fooled by the next one.
///
/// Deleting the Base region is the only edit that makes the reconciler INVENT
/// bytes rather than copy them, so it is the one that can lose prose, relocate a
/// region or tear one in half. The re-parse is part of the assertion: a restore
/// that spliced the bytes in but left them unmatched reports the same refusals and
/// loses the region on the very next read.
#[test]
fn no_prose_is_lost_when_a_region_is_deleted_from_either_ending() {
    for ending in ["\n", "\r\n"] {
        let original = [
            "# Host",
            "",
            "The opening paragraph.",
            "",
            "![[T.base]]",
            "",
            "The closing paragraph.",
            "",
        ]
        .join(ending);
        let edited = original.replace("![[T.base]]", "");

        let result = reconcile_note("Host.md", &original, &edited);

        assert!(
            result.removed_region,
            "{ending:?}: the deletion went unreported"
        );
        assert_eq!(result.refused.len(), 1, "{ending:?}: {:?}", result.refused);
        for word in ["Host", "opening", "paragraph", "closing"] {
            assert!(
                result.text.contains(word),
                "{ending:?}: prose lost: {word:?}\n{}",
                result.text
            );
        }
        let regions = base_regions(&parse_note_with_embeds("Host.md", &result.text));
        assert_eq!(
            regions
                .iter()
                .map(|region| region.base_path.as_deref())
                .collect::<Vec<_>>(),
            [Some("T.base")],
            "{ending:?}: the Base region did not come back as one:\n{}",
            result.text
        );
    }
}

// ---------------------------------------------------------------------------
// The fence survives whatever it carries
// ---------------------------------------------------------------------------

#[test]
fn a_body_holding_a_fence_cannot_close_the_one_around_it() {
    // A property is arbitrary text and a newline in one splits the row, so a cell
    // can put a line of backticks into the body. A fence no longer than that line
    // ends there, and the rest of the rows would be written to disk as prose.
    let provenance = FenceProvenance::new().with_path("Tickets.base");
    for body in ["| a\n```\nleaked |", "| ````` |", "> ```\nleaked"] {
        let projection = HOST.replace("![[Tickets.base]]", &wrap_in_fence(body, &provenance).text);
        let result = reconcile_note("Host.md", HOST, &projection);
        assert_eq!(result.text, HOST, "{body:?}");
        assert_eq!(result.refused, Vec::new(), "{body:?}");
    }
}

#[test]
fn a_view_name_no_info_string_could_hold_still_round_trips() {
    for name in ["a`b", "two\nlines", "back\\slash", "quo\"te", "\\n"] {
        let provenance = FenceProvenance::new().with_path("T.base").with_view(name);
        let info = fence_info(&provenance);
        assert!(!info.contains(['`', '\n']), "{info}");
        assert_eq!(parse_fence_info(&info), Some(provenance), "{name:?}");
    }
}

#[test]
fn a_language_that_only_starts_like_ours_is_not_provenance() {
    assert_eq!(parse_fence_info("base-renderedish path=\"T.base\""), None);
}

// ---------------------------------------------------------------------------
// Pairing a region with the original it replaces
// ---------------------------------------------------------------------------

/// A rendered fence for `path`, with a view when one is named.
fn rendered(path: Option<&str>, view: Option<&str>) -> String {
    let mut provenance = FenceProvenance::new();
    provenance.path = path.map(str::to_string);
    provenance.view = view.map(str::to_string);
    wrap_in_fence("rows", &provenance).text
}

#[test]
fn two_views_of_one_base_swap_places_without_swapping_identities() {
    let original = "![[T.base#A]]\n\n![[T.base#B]]\n";
    let edited = format!(
        "{}\n\n{}\n",
        rendered(Some("T.base"), Some("B")),
        rendered(Some("T.base"), Some("A"))
    );
    let result = reconcile_note("Host.md", original, &edited);
    assert_eq!(result.text, "![[T.base#B]]\n\n![[T.base#A]]\n");
    assert_eq!(result.refused, Vec::new());
}

#[test]
fn deleting_the_first_of_two_live_regions_reports_that_one_alone() {
    // Paired by position alone, the survivor sat where the deleted region had
    // been, matched nothing, and was reported as an insertion.
    let original = "![[One.base]]\n\nprose\n\n![[Two.base]]\n";
    let result = reconcile_note("Host.md", original, "prose\n\n![[Two.base]]\n");
    assert_eq!(result.refused.len(), 1, "{:?}", result.refused);
    assert_eq!(result.refused[0].base_path.as_deref(), Some("One.base"));
    assert_eq!(result.refused[0].reason, "The base region was removed.");
    let one = result.text.find("One.base").expect("restored");
    let two = result.text.find("Two.base").expect("kept");
    assert!(one < two, "{}", result.text);
}

#[test]
fn a_deleted_region_between_two_others_goes_back_between_them() {
    let original = "![[A.base]]\n\n![[B.base]]\n\n![[C.base]]\n";
    let edited = format!(
        "{}\n\n{}\n",
        rendered(Some("A.base"), None),
        rendered(Some("C.base"), None)
    );
    let text = reconcile_note("Host.md", original, &edited).text;
    let at = |name: &str| text.find(name).expect("every region survives");
    assert!(
        at("A.base") < at("B.base") && at("B.base") < at("C.base"),
        "{text}"
    );
}

#[test]
fn an_inline_region_survives_the_deletion_of_an_embed_before_it() {
    let fence = "```base\nviews: []\n```";
    let original = format!("![[One.base]]\n\n{fence}\n");
    let edited = format!("{}\n", rendered(None, None));
    let result = reconcile_note("Host.md", &original, &edited);
    assert!(result.text.contains(fence), "{}", result.text);
    assert_eq!(result.refused.len(), 1, "{:?}", result.refused);
}

// ---------------------------------------------------------------------------
// Summaries
// ---------------------------------------------------------------------------

#[test]
fn every_group_carries_its_own_summaries_footer() {
    let mut result = grouped("table", Some(groups()));
    result.view.summaries = Some(
        [("note.status".to_string(), "Filled".to_string())]
            .into_iter()
            .collect(),
    );
    let markdown = render(&base(), &result, RenderStyle::Structured);
    assert_eq!(
        markdown.matches("|           | 1      |").count(),
        2,
        "{markdown}"
    );
}

#[test]
fn a_grouped_view_with_no_rows_still_shows_its_columns() {
    let mut result = with_rows("table", &["file.name", "note.status"], Vec::new());
    result.groups = Some(Vec::new());
    let markdown = render(&base(), &result, RenderStyle::Structured);
    assert!(markdown.contains("| file name | status |"), "{markdown:?}");
}

#[test]
fn earliest_names_the_day_the_property_holds_in_its_own_zone() {
    // Local midnight east of Greenwich is the day before in UTC.
    let local = chrono::DateTime::parse_from_rfc3339("2024-03-05T00:00:00+02:00").expect("a date");
    let mut only = row("A.md", "A", "x");
    std::sync::Arc::make_mut(&mut only.values).insert(
        "note.due".to_string(),
        BasesValue::Date(BasesDate::new(local, true)),
    );
    let result = summarised_onto(
        with_rows("table", &["note.due"], vec![only]),
        &[("note.due", "Earliest")],
    );
    let markdown = render(&base(), &result, RenderStyle::Structured);
    assert!(summary_line(&markdown).contains("2024-03-05"), "{markdown}");
}

/// Rows that hold a fence of their own, which is the body hardest to put back.
fn stand_in(region: &bases_mcp::render::project::BaseRegionRef) -> String {
    let mut provenance = FenceProvenance::new();
    if let Some(path) = &region.base_path {
        provenance = provenance.with_path(path);
    }
    if let Some(view) = &region.view_name {
        provenance = provenance.with_view(view);
    }
    let body = match region.base_path.as_deref() {
        Some("T.base") => "| a |\n| - |\n| 1 |\n",
        _ => "| a |\n| - |\n| ```\n    b |\n- c\n",
    };
    wrap_in_fence(body, &provenance).text
}

const NOTE_LINES: [&str; 25] = [
    "![[T.base]]",
    "![[T.base]]",
    "![[T.base#All]]",
    "  ![[U.base]]",
    "    ![[U.base]]",
    "```base\nviews: []\n```",
    "```",
    "```md",
    "````",
    "~~~",
    "  ```",
    "    ```",
    "      ```",
    "> ```",
    "- a",
    "- ```",
    "  - b",
    "1. c",
    "text",
    "    text",
    "> quote",
    "# heading",
    "```base-rendered path=\"T.base\"\nold\n```",
    "",
    "",
];

/// A repeatable stream of numbers below a bound.
fn numbers() -> impl FnMut(usize) -> usize {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    move |bound| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % bound as u64) as usize
    }
}

fn region_texts(note: &str) -> Vec<String> {
    let mut texts: Vec<String> = base_regions(&parse_note_with_embeds("N.md", note))
        .iter()
        .map(|region| note[region.start..region.end].to_string())
        .collect();
    texts.sort();
    texts
}

fn random_note(below: &mut impl FnMut(usize) -> usize) -> String {
    let count = 1 + below(12);
    let mut note: String = (0..count)
        .map(|_| format!("{}\n", NOTE_LINES[below(NOTE_LINES.len())]))
        .collect();
    if below(4) == 0 {
        note.pop();
    }
    note
}

#[test]
fn an_unedited_projection_of_any_note_reconciles_to_the_note() {
    let mut below = numbers();
    let mut with_regions = 0;
    for _ in 0..4_000 {
        let note = random_note(&mut below);
        let parsed = parse_note_with_embeds("N.md", &note);
        with_regions += usize::from(!base_regions(&parsed).is_empty());
        let projection = project(&parsed, stand_in);
        let result = reconcile_note("N.md", &note, &projection);
        assert_eq!(result.text, note, "projection:\n{projection}");
        assert!(result.refused.is_empty(), "{note}\n{:?}", result.refused);
        assert_eq!(refuse_reconciled(&note, &projection, &result), None);
    }
    assert!(with_regions > 1_000, "{with_regions}");
}

#[test]
fn a_line_lost_from_an_edited_projection_takes_no_other_line_with_it_unreported() {
    let mut below = numbers();
    let mut written = 0;
    for _ in 0..4_000 {
        let note: String = random_note(&mut below)
            .lines()
            .enumerate()
            .map(|(at, line)| match line {
                "text" => format!("text {at}\n"),
                line => format!("{line}\n"),
            })
            .collect();
        let projection = project(&parse_note_with_embeds("N.md", &note), stand_in);
        let mut lines: Vec<&str> = projection.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let mut deleted = vec![lines.remove(below(lines.len()))];
        if below(3) == 0 && !lines.is_empty() {
            deleted.push(lines.remove(below(lines.len())));
        }
        let prose: Vec<usize> = (0..lines.len())
            .filter(|&at| lines[at].starts_with("text "))
            .collect();
        let mut changed = "";
        if !prose.is_empty() {
            let at = prose[below(prose.len())];
            changed = std::mem::replace(&mut lines[at], "| revised");
        }
        if below(2) == 0 {
            lines.insert(below(lines.len() + 1), "| added");
        }
        if below(2) == 0 {
            let fence = ["```", "````", "`````"][below(3)];
            let at = below(lines.len() + 1);
            lines.splice(at..at, [fence, "added", fence]);
        }
        let edited: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let result = reconcile_note("N.md", &note, &edited);
        if refuse_reconciled(&note, &edited, &result).is_some() {
            continue;
        }
        assert_eq!(
            region_texts(&result.text),
            region_texts(&note),
            "note:\n{note}\nedited:\n{edited}"
        );
        if !result.refused.is_empty() {
            continue;
        }
        written += 1;
        assert!(
            !result.text.contains("| a |"),
            "note:\n{note}\nedited:\n{edited}"
        );
        let mut left: Vec<&str> = result.text.lines().collect();
        for line in note.lines().filter(|line| !line.is_empty()) {
            match left.iter().position(|other| *other == line) {
                Some(at) => {
                    left.remove(at);
                }
                None => assert!(
                    deleted.contains(&line) || line == changed,
                    "{line}\nnote:\n{note}\nedited:\n{edited}"
                ),
            }
        }
    }
    assert!(written > 1_000, "{written}");
}
