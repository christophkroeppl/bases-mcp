//! Summaries are expressions over `values`, not reductions coded here.
//!
//! Obsidian's built-ins ARE expressions — `Average` is
//! `values.mean().round(2)` — chosen by the type of a column's first non-null
//! value. Evaluating the same expressions instead of reimplementing each
//! reduction keeps the summary answers tied to the measured expression
//! semantics (the whole-list divisor in `mean`, strict equality in `unique`,
//! a date `Range` as a duration) rather than to a second, drifting copy of
//! them. A Base-level `summaries:` entry of the same name overrides a
//! built-in, because that is the lookup Obsidian performs.
//!
//! Expressions are parsed once per render (`prepare`) and evaluated per table
//! — per group, when the view is grouped — against that table's `values`,
//! nulls included. The context binds `values` and nulls for `file`, `note`,
//! `formula` and `this`: a summary is a function of its column alone, so no
//! other identifier may reach a note, a host, or the vault.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ast::Node;
use crate::base::{BaseFile, BaseView, ResolvedRow, canonical};
use crate::error::{BasesError, Result};
use crate::evaluator::{EvalContext, evaluate};
use crate::parser::parse;
use crate::render::markdown::RenderColumn;
use crate::value::{BasesDate, BasesValue, FileAccessors, FileValue};

/// Which built-in expression set a column's first non-null value selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Number,
    Date,
    Boolean,
    Any,
}

/// One column's parsed summary, resolved once per render.
///
/// Parsing here rather than per group matters because a grouped view evaluates
/// the same summary once per group, and re-parsing would repeat identical work
/// — and would repeat any parse failure once per group instead of once.
enum Plan {
    Custom {
        name: String,
        ast: Node,
    },
    Builtin {
        name: String,
        expressions: BTreeMap<Category, Node>,
    },
    /// Our extension: Obsidian has no `Count`; it counts the table's rows.
    Count,
}

/// A render's summaries, parsed and carrying the one context they evaluate in.
///
/// The file (when a vault supplied one) rides on the template context so link
/// comparisons inside a summary resolve through it, and the clock is the one the
/// rows were evaluated at, so `now()` in a footer is the `now()` of its column.
pub struct PreparedSummaries {
    template: EvalContext,
    plans: Vec<Option<Plan>>,
}

/// Resolve and parse every rendered column's summary for one render.
///
/// A name found under the Base's `summaries:` is a custom expression and wins
/// over a built-in of the same name; `Count` is the one name of ours with no
/// Obsidian built-in behind it; a name that is neither custom nor built-in is
/// a hard error, because a blank cell would hide a misspelled summary behind
/// an empty footer. Columns the view does not render never reach this.
pub fn prepare(
    base: &BaseFile,
    view: &BaseView,
    columns: &[RenderColumn],
    file: Option<&FileValue>,
    clock: &BasesDate,
) -> Result<Option<PreparedSummaries>> {
    let Some(summaries) = &view.summaries else {
        return Ok(None);
    };
    let template = EvalContext::new(file.cloned().unwrap_or_else(stub_file), clock.clone());
    let mut plans = Vec::with_capacity(columns.len());
    for column in columns {
        // Keyed on the canonical ID, so a view may summarise `status` or
        // `note.status` and mean the same column.
        let spec = summaries
            .iter()
            .find(|(id, _)| canonical(id) == column.id)
            .map(|(_, spec)| spec.as_str());
        let Some(spec) = spec else {
            plans.push(None);
            continue;
        };
        if let Some(expression) = base.summaries.get(spec) {
            let ast = parse(expression).map_err(|error| error.with_construct(spec.to_string()))?;
            plans.push(Some(Plan::Custom {
                name: spec.to_string(),
                ast,
            }));
        } else if spec == "Count" {
            plans.push(Some(Plan::Count));
        } else if is_builtin_name(spec) {
            plans.push(Some(Plan::Builtin {
                name: spec.to_string(),
                expressions: builtin_expressions(spec)?,
            }));
        } else {
            return Err(unknown_summary(spec));
        }
    }
    // No footer for a view that summarises nothing it shows.
    Ok(plans
        .iter()
        .any(Option::is_some)
        .then_some(PreparedSummaries { template, plans }))
}

/// The summary cells for one table: every row of it, or that group when grouped.
///
/// `values` holds the column's value for EVERY row, nulls included, because
/// the built-in expressions count them (`Empty`, `Filled`, the divisor of
/// `mean`) and a custom expression may too. Absent and explicit null are the
/// same value here, exactly as they are to a cell.
pub fn cells(
    prepared: &PreparedSummaries,
    columns: &[RenderColumn],
    rows: &[ResolvedRow],
) -> Result<Vec<String>> {
    columns
        .iter()
        .zip(&prepared.plans)
        .map(|(column, plan)| {
            let Some(plan) = plan else {
                return Ok(String::new());
            };
            let values: Vec<BasesValue> = rows
                .iter()
                .map(|row| {
                    row.values
                        .get(&column.id)
                        .cloned()
                        .unwrap_or(BasesValue::Null)
                })
                .collect();
            Ok(match plan {
                Plan::Count => rows.len().to_string(),
                Plan::Custom { name, ast } => {
                    evaluate_summary(ast, name, &prepared.template, &values)?
                }
                Plan::Builtin { name, expressions } => {
                    // No non-null value at all: every built-in is blank, even
                    // `Empty`, because there is no type to choose a set for.
                    // A name that does not fit the chosen type is blank too.
                    // `Count` above and custom summaries are exempt: they run.
                    let Some(category) = values
                        .iter()
                        .find(|value| !matches!(value, BasesValue::Null))
                        .map(category_of)
                    else {
                        return Ok(String::new());
                    };
                    match expressions.get(&category) {
                        Some(ast) => evaluate_summary(ast, name, &prepared.template, &values)?,
                        None => String::new(),
                    }
                }
            })
        })
        .collect()
}

/// The category a built-in set is chosen by: the constructor of the column's
/// FIRST non-null value, numbers, dates and booleans each getting their own
/// set and everything else sharing the `any` set.
fn category_of(value: &BasesValue) -> Category {
    match value {
        BasesValue::Number(_) => Category::Number,
        BasesValue::Date(_) => Category::Date,
        BasesValue::Bool(_) => Category::Boolean,
        _ => Category::Any,
    }
}

/// Whether `spec` names a built-in for at least one category.
fn is_builtin_name(spec: &str) -> bool {
    [
        Category::Number,
        Category::Date,
        Category::Boolean,
        Category::Any,
    ]
    .iter()
    .any(|category| builtin_expression(spec, *category).is_some())
}

/// Obsidian's built-in summaries, as the expressions they are.
///
/// The set is chosen per category, so a name can be built-in for one type and
/// blank for another (`Range` subtracts numbers and spans dates, but a boolean
/// has neither). The `any` three are not a fourth category: they fit every
/// type, numbers and dates included, because counting blanks and distinct
/// values needs no particular constructor. `Count` is deliberately absent: it
/// is our extension, handled as a row count rather than an expression.
fn builtin_expression(spec: &str, category: Category) -> Option<&'static str> {
    use Category::{Boolean, Date, Number};
    match spec {
        "Empty" => return Some("values.filter(value.isType(\"null\")).length"),
        "Filled" => return Some("values.filter(!value.isType(\"null\")).length"),
        "Unique" => return Some("values.unique().length"),
        _ => {}
    }
    Some(match (spec, category) {
        ("Average", Number) => "values.mean().round(2)",
        ("Min", Number) => "values.min()",
        ("Max", Number) => "values.max()",
        ("Sum", Number) => "values.sum().round(2)",
        ("Range", Number) => "values.max() - values.min()",
        ("Median", Number) => "values.median()",
        ("Stddev", Number) => "values.stddev().round(2)",
        ("Earliest", Date) => "values.earliest()",
        ("Latest", Date) => "values.latest()",
        ("Range", Date) => "(values.latest() - values.earliest())",
        ("Checked", Boolean) => "values.filter(value == true).length",
        ("Unchecked", Boolean) => "values.filter(value == false).length",
        _ => return None,
    })
}

/// Parse every expression a built-in name has, once, for whichever category
/// a table's first value turns out to select.
fn builtin_expressions(spec: &str) -> Result<BTreeMap<Category, Node>> {
    let mut expressions = BTreeMap::new();
    for category in [
        Category::Number,
        Category::Date,
        Category::Boolean,
        Category::Any,
    ] {
        if let Some(source) = builtin_expression(spec, category) {
            let ast = parse(source).map_err(|error| error.with_construct(spec.to_string()))?;
            expressions.insert(category, ast);
        }
    }
    Ok(expressions)
}

/// Evaluate one summary expression against a column's values, as a cell.
///
/// The bindings null out every identifier but `values`: lambdas inside the
/// expression still bind their own `value`/`index`/`acc` on top of these, and
/// `this.x` answers null through the evaluator's bindings check rather than
/// naming a host this render does not have. Failures name the summary itself,
/// because that is the construct the Base author wrote and must fix.
fn evaluate_summary(
    ast: &Node,
    name: &str,
    template: &EvalContext,
    values: &[BasesValue],
) -> Result<String> {
    let mut bindings: BTreeMap<String, BasesValue> = BTreeMap::from([
        ("this".to_string(), BasesValue::Null),
        ("file".to_string(), BasesValue::Null),
        ("note".to_string(), BasesValue::Null),
        ("formula".to_string(), BasesValue::Null),
    ]);
    bindings.insert("values".to_string(), BasesValue::List(values.to_vec()));
    let ctx = template.clone().with_bindings(bindings);
    let value = evaluate(ast, &ctx).map_err(|error| error.with_construct(name.to_string()))?;
    Ok(if matches!(value, BasesValue::Null) {
        String::new()
    } else {
        value.to_display_string()
    })
}

/// A summary name that is neither custom nor built-in, as a hard error.
///
/// The message lists the built-ins and says where a custom one must be defined,
/// because the fix is always one of those two and a bare "unknown" sends the
/// author hunting through the Base for a name that was never there.
fn unknown_summary(spec: &str) -> BasesError {
    BasesError::new(format!(
        "Unknown summary \"{spec}\". Built-in summaries are Average, Min, Max, Sum, Range, \
         Median, Stddev, Earliest, Latest, Checked, Unchecked, Empty, Filled, Unique, Count. \
         A custom summary must be defined under the Base's `summaries:`."
    ))
    .with_construct(spec)
}

/// A file with no vault behind it, for renders a caller made without one.
///
/// Its resolver answers nothing, so link comparisons in a summary fall back to
/// raw spellings — the honest answer when no vault exists to resolve through,
/// and visibly different from a vault-backed render rather than silently the
/// same. The identifier itself is bound to null in summaries; this file exists
/// only to carry that resolver.
fn stub_file() -> FileValue {
    let accessors = FileAccessors {
        tags: Arc::new(Vec::new),
        links: Arc::new(Vec::new),
        embeds: Arc::new(Vec::new),
        backlinks: Arc::new(Vec::new),
        properties: Arc::new(BTreeMap::new),
        ctime: Arc::new(|| crate::value::BasesDate::from_millis(0)),
        mtime: Arc::new(|| crate::value::BasesDate::from_millis(0)),
        size: Arc::new(|| 0),
        tasks: Arc::new(Vec::new),
        resolve: Arc::new(|_: &str| None),
        links_to: Arc::new(|_: &str| false),
    };
    FileValue::new(String::new(), accessors)
}
