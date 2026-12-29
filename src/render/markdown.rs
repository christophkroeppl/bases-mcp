//! Markdown rendering.
//!
//! Two surfaces, and the split is deliberate. `flat` reproduces what
//! `obsidian base:query format=md` emits, probed on Obsidian 1.13.7: ONE
//! GitHub-flavoured markdown table for every view type, with the cells CENTRED,
//! no group headers and no summaries footer. It is a lossy export format, and it
//! is compared against the CLI byte for byte, so its centring and its column
//! widths are load-bearing rather than cosmetic.
//!
//! `structured` is the agent-facing Projection. It keeps what an agent needs in
//! order to read a view -- `groupBy` headers, a `summaries` footer, `list` and
//! `map` as markdown lists -- and LEFT-aligns its cells, which scans far better
//! than the CLI's centred output. It is never written to disk, so it carries no
//! parity obligation. See `docs/divergences.md`.
//!
//! Cards and kanban have no faithful markdown equivalent, so they are flattened
//! into a table. That is an intentional simplification, not an accident.
//!
//! Observed details both surfaces reproduce:
//!   * Column headers are DISPLAY NAMES, not Property IDs.
//!   * A null or absent cell renders as an EMPTY cell, not `-` or `null`.
//!   * List values are joined with ", " and tags keep their leading `#`.
//!   * Cells are centred with padding, which `flat` must keep for parity.

use crate::base::{BaseFile, BaseView, QueryResult, ResolvedRow, canonical};
use crate::error::Result;
use crate::labels::display_name_for;
use crate::render::summary::{
    PreparedSummaries, cells as summary_cells, prepare as prepare_summaries,
};
use crate::value::{BasesValue, FileValue};

/// A rendered column: the Property ID its rows are keyed by, and its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderColumn {
    /// Canonical Property ID.
    pub id: String,
    /// Header text: the display name when one is configured.
    pub header: String,
}

/// How much structure a rendered view keeps.
///
/// `Flat` is CLI-exact: `obsidian base:query format=md` renders EVERY view type
/// as the same centred flat markdown table, ignoring `groupBy` and `summaries`.
///
/// `Structured` renders `list` and `map` as markdown lists and every other view
/// type as a left-aligned markdown table, keeping group headers and a summaries
/// footer. This is the agent-facing Projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderStyle {
    /// The `format=md` export format. The parity surface.
    #[default]
    Flat,
    /// The Projection surface.
    Structured,
}

/// How a table pads its cells to a common width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableAlign {
    /// What Obsidian does, and therefore what `flat` must do.
    Centre,
    /// Left alignment, so a column's text lines up down the table.
    Left,
}

/// View types `structured` renders as a markdown list. Everything else is a
/// table, including types no version of this server has heard of: the view type
/// is a documented open namespace that plugins own, so an unrecognised one
/// degrades to a table rather than failing the whole render.
fn renders_as_list(view: &BaseView) -> bool {
    matches!(view.view_type.as_str(), "list" | "map")
}

/// The columns a view shows, in order.
///
/// A view with no `order` shows `file.name` alone. Obsidian's accessor is
/// `this.order || ["file.name"]`, and the `||` fires only for an ABSENT
/// `order`: an empty array is TRUTHY in JavaScript, not falsy, so `order: []`
/// is not "no order" -- `getOrder()` answers `[]` and the view has NO columns
/// at all.
///
/// The fallback is NOT the Base's declared properties. The CLI builds both its
/// JSON rows and its markdown table from `getOrder()`, so a property the Base
/// DECLARES is not a column unless the view ORDERS it.
fn view_order(view: &BaseView) -> Vec<String> {
    match view.order.as_deref() {
        Some(ids) => ids.to_vec(),
        None => vec!["file.name".to_string()],
    }
}

/// Render without a vault: summaries evaluate, but nothing in them resolves,
/// because there is no vault to resolve through. See [`render_markdown_in`].
pub fn render_markdown(
    base: &BaseFile,
    result: &QueryResult,
    style: RenderStyle,
) -> Result<String> {
    render_markdown_with(base, result, style, None)
}

/// Render with a vault file supplying link resolution for summaries.
///
/// A summary is an expression, and an expression comparing links has to
/// resolve them through the vault the rows came from; `file` is that vault's
/// handle on the Base being rendered. The flat style never evaluates
/// summaries, so it ignores `file` entirely.
pub fn render_markdown_in(
    base: &BaseFile,
    result: &QueryResult,
    style: RenderStyle,
    file: &FileValue,
) -> Result<String> {
    render_markdown_with(base, result, style, Some(file))
}

/// The shared body of both entry points, with the vault file optional.
fn render_markdown_with(
    base: &BaseFile,
    result: &QueryResult,
    style: RenderStyle,
    file: Option<&FileValue>,
) -> Result<String> {
    if style == RenderStyle::Flat {
        let columns = render_columns(base, &result.view);
        return Ok(table_for(&columns, &result.rows, TableAlign::Centre, None));
    }
    if renders_as_list(&result.view) {
        return Ok(render_as_list(base, result));
    }
    render_as_table(base, result, file)
}

/// The columns a view renders, as Property IDs paired with their headers.
pub fn render_columns(base: &BaseFile, view: &BaseView) -> Vec<RenderColumn> {
    view_order(view)
        .into_iter()
        .map(|id| RenderColumn {
            id: canonical(&id),
            // `display_name_for` canonicalises again, and Obsidian matches a
            // configured `displayName` on the canonical ID only -- a bare key is
            // dead config, not a fallback. See `src/labels.rs`.
            header: display_name_for(base, &id),
        })
        .collect()
}

/// The value a row holds for a Property ID, or `None` when it holds none.
///
/// Absent and `null` are the same thing to a CELL -- both render blank, exactly
/// as they do in Obsidian -- but they are not the same thing to a summary, which
/// counts a column's blanks, so the difference is kept rather than flattened.
fn cell_value<'a>(row: &'a ResolvedRow, id: &str) -> Option<&'a BasesValue> {
    row.values
        .get(id)
        .filter(|value| !matches!(value, BasesValue::Null))
}

/// A cell's text. An absent value is an EMPTY cell, matching Obsidian -- note
/// this is not the same as an empty-string property, but both render blank.
fn to_cell_text(value: Option<&BasesValue>) -> String {
    value.map_or_else(String::new, BasesValue::to_display_string)
}

/// A table cell's text as Obsidian writes it: `|` becomes `\|`, and a newline
/// is left alone, so it still splits the row. See `docs/divergences.md`.
fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// Render a table of `columns` over `rows`.
///
/// `widths` is `None` for a standalone table, and supplied when a table and its
/// summaries footer must line up.
fn table_for(
    columns: &[RenderColumn],
    rows: &[ResolvedRow],
    align: TableAlign,
    widths: Option<&[usize]>,
) -> String {
    let measured;
    let widths = match widths {
        Some(known) => known,
        None => {
            measured = column_widths(columns, rows, &[]);
            &measured
        }
    };

    let headers: Vec<String> = columns
        .iter()
        .map(|column| escape_cell(&column.header))
        .collect();
    let body: Vec<String> = rows
        .iter()
        .map(|row| pad_cells(&row_cells(columns, row), widths, align))
        .collect();

    let mut lines = vec![
        table_line(columns, &pad_cells(&headers, widths, align)),
        table_line(columns, &rule(widths)),
    ];
    lines.extend(body.into_iter().map(|cells| table_line(columns, &cells)));
    lines.join("\n")
}

/// One line of a markdown table.
///
/// Obsidian builds every line as a `|` followed by one `|`-terminated run per
/// column, so a table with NO columns -- which is what `order: []` produces --
/// is a line of just `|`, not `|  |`.
fn table_line(columns: &[RenderColumn], cells: &str) -> String {
    if columns.is_empty() {
        "|".to_string()
    } else {
        format!("| {cells} |")
    }
}

/// Every column's cell text for one row, in column order.
fn row_cells(columns: &[RenderColumn], row: &ResolvedRow) -> Vec<String> {
    columns
        .iter()
        .map(|column| escape_cell(&to_cell_text(cell_value(row, &column.id))))
        .collect()
}

/// The `---` rule under a header row, one dash run per column.
fn rule(widths: &[usize]) -> String {
    widths
        .iter()
        .map(|width| "-".repeat(*width))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Column widths, shared by a table and the summaries footer beneath it.
///
/// The footer has to be measured TOGETHER with the rows, or it comes out
/// narrower than the table it is summarising and the whole point of the footer
/// -- reading it against the column above -- is lost.
fn column_widths(
    columns: &[RenderColumn],
    rows: &[ResolvedRow],
    extra_cells: &[String],
) -> Vec<usize> {
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let mut width = display_width(&escape_cell(&column.header)).max(display_width(
                extra_cells.get(index).map_or("", String::as_str),
            ));
            for row in rows {
                width = width.max(display_width(&escape_cell(&to_cell_text(cell_value(
                    row, &column.id,
                )))));
            }
            // Obsidian never emits a narrower column than the rule it needs.
            width.max(3)
        })
        .collect()
}

/// Pad each cell to its column's width, then join with ` | `.
///
/// Generic over the cell spelling because a header row borrows its text while a
/// body row and a summary row own theirs, and the padding is identical either
/// way.
fn pad_cells<S: AsRef<str>>(cells: &[S], widths: &[usize], align: TableAlign) -> String {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| {
            let cell = cell.as_ref();
            let width = widths
                .get(index)
                .copied()
                .unwrap_or_else(|| display_width(cell));
            match align {
                TableAlign::Centre => centre(cell, width),
                TableAlign::Left => pad_end(cell, width),
            }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Obsidian centres its table cells, so `flat` does too.
fn centre(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(display_width(text));
    if pad == 0 {
        return text.to_string();
    }
    let left = pad / 2;
    format!("{}{}{}", " ".repeat(left), text, " ".repeat(pad - left))
}

/// Left-alignment, so a column's text lines up down the table.
fn pad_end(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(display_width(text));
    format!("{text}{}", " ".repeat(pad))
}

/// How many terminal columns `text` occupies.
///
/// Character count, not UTF-16 code units or bytes, so emoji in a cell do not
/// skew the alignment. East-Asian wide characters and emoji are two columns,
/// combining marks and the zero-width joiner are none.
pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            let code = ch as u32;
            // Zero-width joiner, variation selectors and combining marks.
            if code == 0x200d || (0x0300..=0x036f).contains(&code) {
                return 0;
            }
            if code == 0xfe0f || code == 0xfe0e {
                return 0;
            }
            // One column, or two -- never zero: a zero here would silently eat a
            // character and under-size every column it appears in.
            if is_east_asian_wide(code) { 2 } else { 1 }
        })
        .sum()
}

/// Whether a code point takes two terminal columns.
///
/// The ranges are the TypeScript's, probed rather than derived from a table:
/// the top one stops at `0x3fffd`, which excludes the two unassigned code points
/// below the plane-3 boundary. Widening it would be a silent divergence.
fn is_east_asian_wide(code: u32) -> bool {
    matches!(code,
        0x1100..=0x115f
        | 0x2e80..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1f9ff
        | 0x20000..=0x3fffd)
}

/// A table view, keeping its group headers and its summaries footer.
fn render_as_table(
    base: &BaseFile,
    result: &QueryResult,
    file: Option<&FileValue>,
) -> Result<String> {
    let columns = render_columns(base, &result.view);
    // Parsed once for the whole render, then evaluated per table: a grouped
    // view summarises group by group, and neither the parsing nor the clock
    // may be redone for each group.
    let prepared = prepare_summaries(base, &result.view, &columns, file)?;

    // A grouped view with no rows has no groups, and still has columns: it falls
    // through to the empty table an ungrouped view gets rather than to nothing.
    if let Some(groups) = result.groups.as_ref().filter(|groups| !groups.is_empty()) {
        let mut out = String::new();
        for group in groups {
            out.push_str(&format!("**{}**\n\n", group.key));
            // Summarised per group, which is what Obsidian's own table shows.
            out.push_str(&table_with_footer(
                &columns,
                prepared.as_ref(),
                &group.rows,
            )?);
            out.push_str("\n\n");
        }
        return Ok(one_trailing_newline(&out));
    }
    table_with_footer(&columns, prepared.as_ref(), &result.rows)
}

/// A left-aligned table, and its summaries footer when the view has one.
fn table_with_footer(
    columns: &[RenderColumn],
    prepared: Option<&PreparedSummaries>,
    rows: &[ResolvedRow],
) -> Result<String> {
    // Measure the summaries footer together with the rows, so the footer lines up
    // under the table instead of being squeezed to its own narrower widths.
    let cells = prepared
        .map(|prepared| {
            summary_cells(prepared, columns, rows).map(|cells| {
                cells
                    .into_iter()
                    .map(|cell| escape_cell(&cell))
                    .collect::<Vec<String>>()
            })
        })
        .transpose()?;
    let widths = column_widths(columns, rows, cells.as_deref().unwrap_or(&[]));

    let table = table_for(columns, rows, TableAlign::Left, Some(&widths));
    let Some(cells) = cells else {
        return Ok(table);
    };
    Ok(format!(
        "{table}\n\n{}",
        summary_table(columns, &cells, &widths)
    ))
}

/// A list view: the primary column becomes the bullet text and the rest are
/// appended as `header: value` pairs.
///
/// Blank values are dropped rather than rendered as `- Header: `, because a row
/// with three missing properties should not be three lines of nothing.
fn render_as_list(base: &BaseFile, result: &QueryResult) -> String {
    let columns = render_columns(base, &result.view);

    let emit = |rows: &[ResolvedRow]| -> Vec<String> {
        let mut out = Vec::new();
        for row in rows {
            // A view with NO columns has no primary column, and so no title.
            // `order: []` is that case: the row is still a row, but there is
            // nothing to put on it, so the bullet is bare.
            let Some(primary) = columns.first() else {
                out.push("-".to_string());
                continue;
            };
            let title = to_cell_text(cell_value(row, &primary.id));
            out.push(format!(
                "- {}",
                if title.is_empty() {
                    "(untitled)"
                } else {
                    title.as_str()
                }
            ));
            for column in columns.iter().skip(1) {
                let value = to_cell_text(cell_value(row, &column.id));
                if value.is_empty() {
                    continue;
                }
                out.push(format!("  - {}: {}", column.header, value));
            }
        }
        out
    };

    let Some(groups) = &result.groups else {
        return emit(&result.rows).join("\n");
    };

    let mut out = String::new();
    for group in groups {
        out.push_str(&format!("**{}**\n\n", group.key));
        for line in emit(&group.rows) {
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }
    one_trailing_newline(&out)
}

/// Collapse every trailing newline to exactly one.
///
/// Grouped output is assembled with a blank line after each block, so the last
/// one leaves a stray newline behind that no reader wants.
fn one_trailing_newline(text: &str) -> String {
    format!("{}\n", text.trim_end_matches('\n'))
}

/// The footer: a one-row table reusing the main table's column widths.
fn summary_table(columns: &[RenderColumn], cells: &[String], widths: &[usize]) -> String {
    let labels: Vec<String> = columns
        .iter()
        .map(|column| escape_cell(&column.header))
        .collect();
    [
        table_line(columns, &pad_cells(&labels, widths, TableAlign::Left)),
        table_line(columns, &rule(widths)),
        table_line(columns, &pad_cells(cells, widths, TableAlign::Left)),
    ]
    .join("\n")
}
