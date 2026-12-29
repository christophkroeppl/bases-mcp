//! `groupBy`, `groupOrder` and `limit`: what happens to rows once they matched.
//!
//! The rules were measured on Obsidian 1.16.2; `docs/divergences.md` has the
//! tables. The surprising ones are that `groupOrder` decides which ROWS a view
//! has, and that a limit is spent in sort order before anything is grouped.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use serde_yaml::Value as Yaml;

use crate::note::yaml_property_value;
use crate::stdlib::{SortKey, link_resolved_path, link_subpath, loose_equals_with_resolve};
use crate::value::BasesValue;
use crate::vault::coerce_frontmatter;

use super::parse::Direction;
use super::query::{QueryGroup, ResolvedRow, canonical};

/// Where a link target leads, or `None`. Frontmatter links are stored
/// unresolved, so comparing two of them needs the vault.
type Resolve<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The header of the group of rows that have no value.
const EMPTY: &str = "(empty)";

/// Truncate the SORTED rows, before they are grouped.
///
/// Only a positive limit counts: `limit: 0` is no limit at all. Obsidian runs
/// `rows.splice(limit, rows.length - limit)`, and JavaScript truncates the two
/// arguments separately, so a fractional limit keeps the LAST row as well:
/// `2.5` over eight rows keeps the first two and the eighth.
pub(super) fn apply_limit(mut rows: Vec<ResolvedRow>, limit: Option<f64>) -> Vec<ResolvedRow> {
    let len = rows.len() as f64;
    if let Some(limit) = limit.filter(|limit| *limit > 0.0 && *limit < len) {
        let start = limit as usize;
        let removed = (len - limit) as usize;
        rows.drain(start..start + removed);
    }
    rows
}

/// The `groupOrder` keys, typed as the grouped property would type them.
///
/// `2024-01-03` in the list has to match a date property, and `[[Note]]` a link.
pub(super) fn typed_group_order(property: &str, keys: &[Yaml]) -> Vec<BasesValue> {
    let id = canonical(property);
    let name = id.split_once('.').map_or(id.as_str(), |(_, name)| name);
    keys.iter()
        .map(|key| {
            let one = BTreeMap::from([(name.to_string(), yaml_property_value(name, key))]);
            coerce_frontmatter(&one)
                .remove(name)
                .unwrap_or(BasesValue::Null)
        })
        .collect()
}

/// Which `groupOrder` key a value belongs to; `None` hides the row.
pub(super) fn group_order_index(
    value: &BasesValue,
    keys: &[BasesValue],
    resolve: Resolve<'_>,
) -> Option<usize> {
    keys.iter().position(|key| {
        loose_equals_with_resolve(value, key, resolve)
            // The text of no value is `null`, so `""` does not list a missing one.
            || matches!(key, BasesValue::String(text) if *text == value.element_text())
    })
}

/// What makes two rows members of one group.
#[derive(PartialEq, Eq, Hash)]
enum GroupId {
    /// A resolved link, so two spellings of one target share a group.
    Link(String, String),
    /// Element by element, for the same reason.
    List(Vec<GroupId>),
    /// No value. Not a header, because a note may hold the text `(empty)`.
    Empty,
    /// Everything else, by the header it renders.
    Header(String),
}

/// Split sorted rows into groups. Rows keep the view's order within a group.
///
/// `order` is the typed `groupOrder`, when the view has one; the rows were
/// already narrowed to it. Without it groups sort by VALUE rather than by
/// header, so `2` precedes `10`, and the group with no value is last whichever
/// way the groups run.
pub(super) fn group_rows(
    rows: &[ResolvedRow],
    property: &str,
    direction: Direction,
    order: Option<&[BasesValue]>,
    resolve: Resolve<'_>,
) -> Vec<QueryGroup> {
    let id = canonical(property);
    let mut slots: HashMap<GroupId, usize> = HashMap::new();
    let mut groups: Vec<(BasesValue, QueryGroup)> = Vec::new();
    for row in rows {
        let value = row.values.get(&id).unwrap_or(&BasesValue::Null);
        let key = group_key(value);
        let slot = *slots.entry(group_id(value, resolve)).or_insert_with(|| {
            groups.push((
                value.clone(),
                QueryGroup {
                    key,
                    rows: Vec::new(),
                },
            ));
            groups.len() - 1
        });
        groups[slot].1.rows.push(row.clone());
    }

    if let Some(order) = order {
        groups.sort_by_cached_key(|(value, _)| group_order_index(value, order, resolve));
    } else {
        // `Reverse` rather than reversing the result: groups the collation calls
        // equal, `a` and `A`, keep their order either way.
        match direction {
            Direction::Asc => groups.sort_by_cached_key(|(value, _)| SortKey::of(value)),
            Direction::Desc => {
                groups.sort_by_cached_key(|(value, _)| Reverse(SortKey::of(value)));
            }
        }
        groups.sort_by_key(|(value, _)| is_blank(value));
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

fn group_id(value: &BasesValue, resolve: Resolve<'_>) -> GroupId {
    if let BasesValue::Link {
        target, resolved, ..
    } = value
        && let Some(path) = link_resolved_path(target, resolved, resolve)
    {
        return GroupId::Link(path, link_subpath(target));
    }
    match value {
        blank if is_blank(blank) => GroupId::Empty,
        // A list of one equals its element.
        BasesValue::List(items) if items.len() == 1 => group_id(&items[0], resolve),
        BasesValue::List(items) => {
            GroupId::List(items.iter().map(|item| group_id(item, resolve)).collect())
        }
        _ => GroupId::Header(group_key(value)),
    }
}

fn is_blank(value: &BasesValue) -> bool {
    match value {
        BasesValue::Null => true,
        BasesValue::String(text) => text.is_empty(),
        BasesValue::List(items) => items.is_empty(),
        _ => false,
    }
}

/// A group's header.
///
/// A null, an empty string and an empty list land on the same one: they are all
/// "this row has no value here", and Obsidian's separate group for the empty
/// string has a heading with nothing in it. See `docs/divergences.md`.
fn group_key(value: &BasesValue) -> String {
    match value {
        blank if is_blank(blank) => EMPTY.to_string(),
        BasesValue::List(items) => items.iter().map(group_key).collect::<Vec<_>>().join(", "),
        // Falling back to the written target when unresolved keeps the row
        // somewhere rather than dropping it into "(empty)".
        BasesValue::Link {
            target, resolved, ..
        } => resolved.clone().unwrap_or_else(|| target.clone()),
        other => other.to_display_string(),
    }
}
