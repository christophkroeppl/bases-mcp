//! The base query pipeline.
//!
//! Stages run in the order Obsidian documents: formulas, then global filters AND
//! view filters, then sort, group, limit. Formulas are evaluated ONCE per note
//! rather than once per (note, column) pair, and are topologically ordered so a
//! formula may reference another formula and see its value.
//!
//! Two ordering rules here are load-bearing and are commented where they
//! happen: an unsorted view orders by `file.name` and not by path, and row order
//! is part of the result rather than an accident of the map iteration.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ast::Node;
use crate::depth::{Depth, FILTER};
use crate::error::{BasesError, MissingThisContext, Result};
use crate::evaluator::{
    EvalContext, ThisContext, evaluate, evaluate_expression, find_this_reference, query_clock,
    read_member,
};
use crate::parser::parse;
use crate::stdlib::SortKey;
use crate::value::{BasesDate, BasesValue};
use crate::vault::Vault;
use crate::vault::source::BASE_EXT;

use super::parse::{BaseFile, BaseView, Direction, FilterNode, SortEntry, select_view};

/// One note that matched, with everything the pipeline computed for it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRow {
    pub path: String,
    /// Computed formula values, keyed by formula name.
    pub formula: Arc<BTreeMap<String, BasesValue>>,
    /// Cached property values, keyed by canonical Property ID.
    pub values: Arc<BTreeMap<String, BasesValue>>,
}

/// Rows sharing one `groupBy` value.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryGroup {
    /// The group key, as a display string.
    pub key: String,
    pub rows: Vec<ResolvedRow>,
}

/// Everything one view resolved to.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub base_path: String,
    pub view: BaseView,
    pub rows: Vec<ResolvedRow>,
    /// Present only when the view has a `groupBy`.
    pub groups: Option<Vec<QueryGroup>>,
    /// Pre-limit match count, which is what the UI's "N of M" reports.
    pub total: usize,
    /// The Host note bound to `this`, when one was supplied.
    pub context: Option<String>,
    /// Problems that did not prevent a result, e.g. one bad filter.
    pub warnings: Vec<String>,
}

/// What to resolve, and what to bind `this` to.
#[derive(Debug, Clone, Default)]
pub struct QueryOptions {
    /// The Host note path; binds `this`.
    pub context: Option<String>,
    pub view: Option<String>,
}

/// Resolve a base's rows.
///
/// Throws rather than returning an empty result when a base references `this`
/// and no host was supplied: the Obsidian CLI returns `[]` in that case, and
/// silently mirroring that is exactly what makes the behaviour undebuggable.
pub fn query_base(
    vault: &Arc<Vault>,
    base_path: &str,
    base: &BaseFile,
    options: &QueryOptions,
) -> Result<QueryResult> {
    // One reading of the vault for the whole query, whatever reloads meanwhile.
    let vault = &vault.snapshot();
    let view = select_view(base, options.view.as_deref())?;
    let this_value = resolve_host_note(vault, options.context.as_deref())?;

    // ONE clock for the whole query, sampled once. Every row's context gets this
    // same instant, so two rows cannot disagree about `today()` or `now()`, and
    // a view cannot straddle local midnight mid-resolution. It is deliberately
    // not a per-row value: a note's mtime is a property of the note.
    let clock = query_clock();

    // Formulas first: they may reference each other, so order them. A cycle is
    // reported before any parse error, and parse errors surface in evaluation
    // order, as they did when the ordering pass parsed on its own.
    let mut formulas: Vec<(String, Node)> = Vec::with_capacity(base.formulas.len());
    for (name, parsed) in compile_formulas(&base.formulas)? {
        let node = parsed.map_err(|error| {
            BasesError::new(format!(
                "Formula \"{name}\" failed to parse: {}",
                error.display_message()
            ))
            .with_construct(&name)
            .with_note(base_path)
        })?;
        formulas.push((name, node));
    }

    // Pre-parse the filters once rather than per note.
    let global_filter = compile_filter(base.filters.as_ref(), "filters", base_path)?;
    let view_filter = compile_filter(
        view.filters.as_ref(),
        &format!("views.{}.filters", view.name),
        base_path,
    )?;

    // Before any row, for the same reason `evaluate_expression` scans first: a
    // `this` behind a short-circuit would otherwise be reached for some notes and
    // not for others, and D1 promises a refusal rather than a partial answer.
    if this_value.is_none() {
        let reference = formulas
            .iter()
            .find_map(|(_, node)| find_this_reference(node))
            .or_else(|| global_filter.as_ref().and_then(filter_this_reference))
            .or_else(|| view_filter.as_ref().and_then(filter_this_reference));
        if let Some(base) = reference {
            return Err(MissingThisContext { base }.into());
        }
    }

    let mut matched: Vec<EvalContext> = Vec::new();
    for note_path in vault.note_paths() {
        let mut ctx = context_for(vault, &note_path, this_value.as_ref(), &clock);
        // Every formula, once, for this note. `ctx.formula` is filled as we go so
        // a formula referencing another sees the value already computed for it.
        for (name, node) in &formulas {
            let value = evaluate(node, &ctx)?;
            Arc::make_mut(&mut ctx.formula).insert(name.clone(), value);
        }
        if let Some(filter) = &global_filter
            && !run_filter(filter, &ctx)?
        {
            continue;
        }
        if let Some(filter) = &view_filter
            && !run_filter(filter, &ctx)?
        {
            continue;
        }
        matched.push(ctx);
    }

    let total = matched.len();

    // Cache the property values each row needs, after filtering: a note that
    // matched nothing never pays for them. The columns stay a second pass, so
    // a filter error in a later note still wins over a column error earlier.
    let columns: Vec<(String, CompiledProperty)> = collect_properties(base, view)
        .into_iter()
        .map(|id| {
            let column = CompiledProperty::compile(&id, this_value.is_some());
            (id, column)
        })
        .collect();
    let mut rows: Vec<ResolvedRow> = Vec::with_capacity(total);
    for ctx in matched {
        let mut values = BTreeMap::new();
        for (id, column) in &columns {
            values.insert(id.clone(), column.resolve(&ctx)?);
        }
        rows.push(ResolvedRow {
            path: ctx.file.path.clone(),
            formula: ctx.formula,
            values: Arc::new(values),
        });
    }

    // Sort. `sort` is authoritative; `groupBy` then applies within groups.
    sort_rows(&mut rows, &sort_spec(view));

    // Limit. Obsidian's `limit` is a NUMBER and only a POSITIVE one counts:
    // `limit: 0` is not "keep nothing", it is "no limit at all". And the
    // truncation is applied to the SORTED list, BEFORE the grouping, so the
    // budget is spent in sort order rather than in group order.
    let budget = view
        .limit
        .filter(|limit| *limit > 0.0)
        .map(|limit| limit as usize);
    let rows = match budget {
        Some(budget) => rows.into_iter().take(budget).collect(),
        None => rows,
    };

    let groups = view
        .group_by
        .as_ref()
        .map(|group| group_rows(&rows, &group.property, group.direction));

    Ok(QueryResult {
        base_path: base_path.to_string(),
        view: view.clone(),
        rows,
        groups,
        total,
        context: options.context.clone(),
        warnings: Vec::new(),
    })
}

/// Bind `this` to the Host note, or refuse the value in the one voice every
/// caller uses.
///
/// Absent (`None`) is the one value that is not an error, because it is how a
/// caller says "this base does not need a host note". Every other value must name
/// a note, and each way of failing to is named for what it actually is: a
/// `.base` and a folder both EXIST in the vault, so reporting either as missing
/// sends the agent hunting for a typo in a file it can already see.
pub fn resolve_host_note(vault: &Arc<Vault>, context: Option<&str>) -> Result<Option<ThisContext>> {
    let Some(context) = context else {
        return Ok(None);
    };
    if context.trim().is_empty() {
        return Err(bad_context(context, "is empty"));
    }

    // `resolve` indexes notes only, so a value that lands here resolved to
    // nothing: it is a path, but not to a note.
    let resolved = vault
        .resolve(context)
        .filter(|path| vault.note(path).is_some());
    let Some(resolved) = resolved else {
        return Err(bad_context(context, &describe_non_note(vault, context)));
    };
    let record = vault.note(&resolved).expect("a resolved path is indexed");
    Ok(Some(ThisContext {
        file: Arc::new(vault.file_value(&resolved)),
        note: Arc::clone(&record.frontmatter),
    }))
}

/// What the value turned out to be, for the message that refuses it.
fn describe_non_note(vault: &Vault, context: &str) -> String {
    // A trailing slash names the same folder as its absence, and an agent that got
    // `Projects/` deserves to be told it is a folder rather than that it does not
    // exist -- the same file it just named without the slash.
    let wanted = context.strip_suffix('/').unwrap_or(context);

    // A folder is checked before a base, because `Tickets` is both the folder and
    // the base's stem; the folder is what an agent naming it almost always means,
    // and it is the reading that is true either way.
    let prefix = format!("{wanted}/");
    let is_folder = vault
        .note_paths()
        .iter()
        .chain(vault.base_paths().iter())
        .any(|path| path.starts_with(&prefix));
    if is_folder {
        return format!("\"{context}\" is a folder, and a folder is never a Host note");
    }

    let is_base = vault
        .base_paths()
        .iter()
        .any(|path| path == wanted || *path == format!("{wanted}{BASE_EXT}"));
    if is_base {
        return format!("\"{context}\" is a .base file, and a Base is never a Host note");
    }

    format!("\"{context}\" does not exist in this vault")
}

/// The one refusal, naming the field, the value and the expectation.
///
/// `note` carries the offending path so a client can act on it without parsing
/// prose. The tail is the same for every cause because the fix is the same: pass
/// the Host note, or drop the field when the base does not need one.
fn bad_context(context: &str, what: &str) -> BasesError {
    BasesError::new(format!(
        "`context` {what}. It must be the path of the Host note that binds `this` -- the note a \
         Base is embedded in, e.g. \"Projects/SomeProject.md\" -- or omitted for a Base that does \
         not reference `this`."
    ))
    .with_note(context)
}

/// A filter tree with every expression already parsed.
enum CompiledFilter {
    Expression(Node),
    And(Vec<CompiledFilter>),
    Or(Vec<CompiledFilter>),
    Not(Vec<CompiledFilter>),
}

fn compile_filter(
    node: Option<&FilterNode>,
    where_: &str,
    base_path: &str,
) -> Result<Option<CompiledFilter>> {
    let Some(node) = node else { return Ok(None) };
    Ok(Some(match node {
        FilterNode::Expression(source) => {
            CompiledFilter::Expression(parse(source).map_err(|error| {
                // The construct rides as a field rather than inlined into the prose,
                // because `tools::context_of` lifts it into the tool result.
                // Inlining it lost nothing until the depth guard: no other
                // parse-time refusal carried a construct, so there was none to drop.
                // `Expression` is what says which Base key to pull back, and D4
                // promises a hard error names its construct — flattened here, the
                // depth limit would reach the agent as a sentence with no construct.
                let mut located = BasesError::new(format!(
                    "Filter at {where_} failed to parse: {}",
                    error.message()
                ))
                .with_note(base_path);
                if let Some(construct) = error.construct() {
                    located = located.with_construct(construct);
                }
                located
            })?)
        }
        FilterNode::And(children) => {
            CompiledFilter::And(compile_children(children, where_, base_path)?)
        }
        FilterNode::Or(children) => {
            CompiledFilter::Or(compile_children(children, where_, base_path)?)
        }
        FilterNode::Not(children) => {
            CompiledFilter::Not(compile_children(children, where_, base_path)?)
        }
    }))
}

fn compile_children(
    children: &[FilterNode],
    where_: &str,
    base_path: &str,
) -> Result<Vec<CompiledFilter>> {
    children
        .iter()
        .map(|child| compile_filter(Some(child), where_, base_path))
        .map(|compiled| compiled.map(|c| c.expect("a child filter is never absent")))
        .collect()
}

/// The first `this` reference anywhere in a filter tree.
fn filter_this_reference(filter: &CompiledFilter) -> Option<String> {
    match filter {
        CompiledFilter::Expression(node) => find_this_reference(node),
        CompiledFilter::And(children)
        | CompiledFilter::Or(children)
        | CompiledFilter::Not(children) => children.iter().find_map(filter_this_reference),
    }
}

/// Evaluate a compiled filter.
///
/// `not` is NAND -- "none of these are true" -- which is what the docs specify and
/// what makes a six-sibling `not:` exclude a note matching any one of them.
fn run_filter(filter: &CompiledFilter, ctx: &EvalContext) -> Result<bool> {
    run_filter_within(filter, ctx, &Depth::new())
}

/// The walk itself, against a budget the caller holds.
///
/// A filter tree is a second recursion over attacker-shaped input: `and`/`or`/
/// `not` nest exactly as expressions do, and each level here is a frame in
/// addition to the one the expression inside it spends. It is not the deepest
/// walk in the crate — `normalise_filters` bounds the tree before this sees it,
/// and this runs once per note — so the guard is cheap insurance rather than the
/// thing keeping the process alive. Left unguarded it is the one walk that would
/// still abort if a `CompiledFilter` were ever built from somewhere other than
/// `compile_filter`.
fn run_filter_within(filter: &CompiledFilter, ctx: &EvalContext, depth: &Depth) -> Result<bool> {
    let _level = depth.enter(FILTER)?;
    match filter {
        CompiledFilter::Expression(node) => Ok(evaluate(node, ctx)?.is_truthy()),
        CompiledFilter::And(children) => {
            for child in children {
                if !run_filter_within(child, ctx, depth)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        CompiledFilter::Or(children) => {
            for child in children {
                if run_filter_within(child, ctx, depth)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        CompiledFilter::Not(children) => {
            for child in children {
                if run_filter_within(child, ctx, depth)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

/// Topologically order formulas so a formula may reference another.
///
/// Cycle detection is here rather than left to the evaluator: a formula set that
/// references itself has no values at all, and evaluating it anyway would either
/// recurse forever or silently read an empty namespace.
///
/// The traversal starts from each name in SORTED order, because
/// [`BaseFile::formulas`] is a `BTreeMap` rather than an insertion-ordered map.
/// The TypeScript original walked its object in declaration order, so the chain
/// it reported for a cycle is a rotation of ours: both name the same formulas and
/// the same closing name, and neither is more correct. Making it declaration
/// ordered would mean an insertion-ordered map in [`BaseFile`] purely to move a
/// rotation inside a refusal message, which is not a trade worth making.
pub fn order_formulas(formulas: &BTreeMap<String, String>) -> Result<Vec<String>> {
    Ok(compile_formulas(formulas)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// Parse each formula once and order them, sharing the work between
/// [`order_formulas`] and [`query_base`]. A formula that does not parse has
/// no dependencies; its error rides along and is reported by the caller in
/// evaluation order, after any cycle.
fn compile_formulas(
    formulas: &BTreeMap<String, String>,
) -> Result<Vec<(String, std::result::Result<Node, BasesError>)>> {
    let parsed: BTreeMap<&str, std::result::Result<Node, BasesError>> = formulas
        .iter()
        .map(|(name, source)| (name.as_str(), parse(source)))
        .collect();
    let deps: BTreeMap<&str, BTreeSet<&str>> = formulas
        .keys()
        .map(|name| {
            let mut found = Vec::new();
            if let Ok(ast) = &parsed[name.as_str()] {
                ast.formula_references(&mut found);
            }
            let known = found
                .into_iter()
                .filter_map(|other| formulas.get_key_value(other))
                .map(|(other, _)| other.as_str())
                .collect();
            (name.as_str(), known)
        })
        .collect();

    let mut out: Vec<String> = Vec::with_capacity(formulas.len());
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for name in deps.keys() {
        visit(name, &deps, &mut done, &mut out)?;
    }

    let mut parsed: BTreeMap<String, std::result::Result<Node, BasesError>> = parsed
        .into_iter()
        .map(|(name, result)| (name.to_string(), result))
        .collect();
    Ok(out
        .into_iter()
        .map(|name| {
            let result = parsed.remove(&name).expect("every name was parsed");
            (name, result)
        })
        .collect())
}

/// Depth-first, recording the path so a cycle reports the chain that closed it.
///
/// `stack` holds the names on the way down, which is what turns "there is a
/// cycle" into "these formulas are a cycle". It is an explicit stack rather than
/// recursion because a chain of formulas has no nesting limit: each one is a
/// separate key, so ten thousand of them is a flat file and a stack overflow.
fn visit<'a>(
    start: &'a str,
    deps: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    done: &mut BTreeSet<&'a str>,
    out: &mut Vec<String>,
) -> Result<()> {
    if done.contains(start) {
        return Ok(());
    }
    let children = |name: &str| deps.get(name).into_iter().flatten().copied();
    let mut on_path = BTreeSet::from([start]);
    let mut stack = vec![(start, children(start))];
    while let Some((name, pending)) = stack.last_mut() {
        let name = *name;
        let Some(dep) = pending.next() else {
            stack.pop();
            on_path.remove(name);
            done.insert(name);
            out.push(name.to_string());
            continue;
        };
        if done.contains(dep) {
            continue;
        }
        if !on_path.insert(dep) {
            let chain: Vec<&str> = stack.iter().map(|(name, _)| *name).chain([dep]).collect();
            return Err(BasesError::new(format!(
                "Formulas form a circular reference: {}",
                chain.join(" -> ")
            ))
            .with_construct(dep));
        }
        stack.push((dep, children(dep)));
    }
    Ok(())
}

/// Every Property ID the pipeline must resolve for the row cache.
fn collect_properties(base: &BaseFile, view: &BaseView) -> BTreeSet<String> {
    let mut needed: BTreeSet<String> = base.properties.keys().map(|id| canonical(id)).collect();
    needed.extend(view.order.iter().flatten().map(|id| canonical(id)));
    if let Some(group) = &view.group_by {
        needed.insert(canonical(&group.property));
    }
    needed.extend(view.summaries.iter().flatten().map(|(id, _)| canonical(id)));
    needed.extend(
        view.sort
            .iter()
            .flatten()
            .map(|entry| canonical(&entry.property)),
    );
    needed.insert("file.name".to_string());
    needed.insert("file.path".to_string());
    needed
}

/// Normalise a Property ID: a bare identifier is a note property.
///
/// Obsidian's own UI rewrites bare keys to the prefixed form, so real vaults
/// contain both.
pub fn canonical(id: &str) -> String {
    let trimmed = id.trim();
    for prefix in ["note.", "file.", "formula."] {
        if trimmed.starts_with(prefix) {
            return trimmed.to_string();
        }
    }
    format!("note.{trimmed}")
}

pub fn resolve_property(id: &str, ctx: &EvalContext) -> Result<BasesValue> {
    CompiledProperty::compile(id, ctx.this_value.is_some()).resolve(ctx)
}

/// A Property ID, compiled once per query.
enum CompiledProperty {
    Formula(String),
    Note(String),
    /// `file.*` members are handled natively by the FileValue, and expression
    /// syntax covers them, so the evaluator is reused.
    File(Node),
    /// A parse failure, or a `this` reference with no host: evaluated from its
    /// source at row time, so the error only occurs when there is a row.
    Refused(String),
}

impl CompiledProperty {
    fn compile(id: &str, has_host: bool) -> Self {
        let prop = canonical(id);
        if let Some(name) = prop.strip_prefix("formula.") {
            return Self::Formula(name.to_string());
        }
        if let Some(key) = prop.strip_prefix("note.") {
            return Self::Note(key.to_string());
        }
        match parse(&prop) {
            Ok(node) if has_host || find_this_reference(&node).is_none() => Self::File(node),
            _ => Self::Refused(prop),
        }
    }

    fn resolve(&self, ctx: &EvalContext) -> Result<BasesValue> {
        match self {
            Self::Formula(name) => Ok(ctx.formula.get(name).cloned().unwrap_or(BasesValue::Null)),
            Self::Note(key) => Ok(resolve_note_key(key, ctx)),
            Self::File(node) => evaluate(node, ctx),
            Self::Refused(source) => evaluate_expression(source, ctx),
        }
    }
}

fn resolve_note_key(key: &str, ctx: &EvalContext) -> BasesValue {
    // Looked up, not evaluated: a Property ID is a key and not an
    // expression, so `due-date` is a property and not a subtraction.
    if let Some(value) = ctx.note.get(key) {
        return value.clone();
    }
    // A dotted ID can still reach INTO a value, as `note.tags.length` does.
    match key.split_once('.') {
        Some((head, rest)) => {
            let root = ctx.note.get(head).unwrap_or(&BasesValue::Null);
            rest.split('.')
                .fold(root.clone(), |value, part| read_member(&value, part))
        }
        None => BasesValue::Null,
    }
}

/// The evaluation context for one note.
///
/// `clock` is the query's ONE instant, not anything read per note: see
/// [`query_clock`].
fn context_for(
    vault: &Arc<Vault>,
    path: &str,
    this_value: Option<&ThisContext>,
    clock: &BasesDate,
) -> EvalContext {
    let mut ctx = EvalContext::new(Arc::new(vault.file_value(path)), clock.clone());
    if let Some(record) = vault.note(path) {
        ctx.note = Arc::clone(&record.frontmatter);
    }
    ctx.this_value = this_value.cloned();
    ctx
}

/// The sort a view resolves to, which is never nothing.
///
/// A view with no `sort` is still ordered, and it is NOT path order. Probed on
/// Obsidian 1.13.7: an unsorted view over notes whose names and paths sort
/// differently returns them by `file.name` ascending, regardless of what `order`
/// lists first.
fn sort_spec(view: &BaseView) -> Vec<SortEntry> {
    view.sort
        .clone()
        .filter(|entries| !entries.is_empty())
        .unwrap_or_else(|| {
            vec![SortEntry {
                property: "file.name".to_string(),
                direction: Direction::Asc,
            }]
        })
}

/// One row's place on one sort entry.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum RowKey {
    Checkbox(bool),
    Value(SortKey),
}

/// Sort rows by each entry in turn, then by path so equal rows never swap
/// between runs.
///
/// Keys are computed per column BEFORE sorting, so the order is total whatever
/// the column holds. A pairwise rule ("compare as booleans if either side is
/// one") has cycles in a mixed column, and the standard sort may panic on one.
///
/// Two rules come from Obsidian, measured on 1.14.4 and again on 1.16.2:
///
/// * A null sorts last in BOTH directions, so the direction applies to the
///   comparison of two values and not to the null check.
/// * A checkbox column is the exception: it compares by truthiness, and a
///   missing checkbox is not truthy, so it sorts with the unchecked ones.
fn sort_rows(rows: &mut Vec<ResolvedRow>, sort: &[SortEntry]) {
    let columns: Vec<(String, Direction, bool)> = sort
        .iter()
        .map(|entry| {
            let id = canonical(&entry.property);
            let mut present = rows
                .iter()
                .filter_map(|row| row.values.get(&id))
                .filter(|value| !matches!(value, BasesValue::Null))
                .peekable();
            let is_checkbox = present.peek().is_some()
                && present.all(|value| matches!(value, BasesValue::Bool(_)));
            (id, entry.direction, is_checkbox)
        })
        .collect();

    let mut keyed: Vec<(Vec<RowKey>, ResolvedRow)> = std::mem::take(rows)
        .into_iter()
        .map(|row| {
            let keys = columns
                .iter()
                .map(|(id, _, is_checkbox)| {
                    let value = row.values.get(id).unwrap_or(&BasesValue::Null);
                    if *is_checkbox {
                        RowKey::Checkbox(value.is_truthy())
                    } else {
                        RowKey::Value(SortKey::of(value))
                    }
                })
                .collect();
            (keys, row)
        })
        .collect();

    keyed.sort_by(|(a_keys, a), (b_keys, b)| {
        for ((x, y), (_, direction, _)) in a_keys.iter().zip(b_keys).zip(&columns) {
            let ordering = x.cmp(y);
            let has_null = [x, y].contains(&&RowKey::Value(SortKey::Null));
            let ordering = match direction {
                Direction::Desc if !has_null => ordering.reverse(),
                _ => ordering,
            };
            if ordering.is_ne() {
                return ordering;
            }
        }
        a.path.cmp(&b.path)
    });
    rows.extend(keyed.into_iter().map(|(_, row)| row));
}

fn group_rows(rows: &[ResolvedRow], property: &str, direction: Direction) -> Vec<QueryGroup> {
    let id = canonical(property);
    // A `BTreeMap` keys the groups, and `direction` reverses afterwards. Insertion
    // order is therefore irrelevant: the sort is total over distinct keys.
    let mut map: BTreeMap<String, Vec<ResolvedRow>> = BTreeMap::new();
    for row in rows {
        map.entry(group_key(row.values.get(&id)))
            .or_default()
            .push(row.clone());
    }
    let mut groups: Vec<QueryGroup> = map
        .into_iter()
        // Rows arrive in the view's sort order and keep it within their group.
        .map(|(key, rows)| QueryGroup { key, rows })
        .collect();
    if direction == Direction::Desc {
        groups.reverse();
    }
    groups
}

/// The group key for a value, as a display string.
///
/// `groupBy` ordering is over these strings, so a null and an empty string must
/// land on the same key: they are both "this row has no value here", and putting
/// them in different groups would show one bucket with a header and one without.
fn group_key(value: Option<&BasesValue>) -> String {
    let Some(value) = value else {
        return "(empty)".to_string();
    };
    match value {
        BasesValue::Null => "(empty)".to_string(),
        BasesValue::String(text) if text.is_empty() => "(empty)".to_string(),
        BasesValue::List(items) if items.is_empty() => "(empty)".to_string(),
        BasesValue::List(items) => {
            let mut keys = items
                .iter()
                .map(|item| group_key(Some(item)))
                .collect::<Vec<_>>();
            keys.sort();
            keys.join(", ")
        }
        // A link groups by where it points, so two spellings of one target share a
        // group. Falling back to the written target when unresolved keeps the row
        // somewhere rather than dropping it into "(empty)".
        BasesValue::Link {
            target, resolved, ..
        } => resolved.clone().unwrap_or_else(|| target.clone()),
        // A namespace has no label of its own, so it renders as its content. The
        // TypeScript original stringified it as `[object Object]`, which is a
        // property of `Object.prototype.toString` rather than a decision; the same
        // repair is already recorded for `file.links` in `vault.rs`.
        other => other.to_display_string(),
    }
}
