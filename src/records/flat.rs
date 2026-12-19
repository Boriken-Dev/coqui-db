// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Flattened fields: a nested map of fixed fields kept as a column per field, and how the
//! columns of a table are found from the fields of a record.

use guatiao::schema::SchemaRef;

use super::table::{Def, check_column, column_of};
use crate::value::Value;

/// A field kept as the columns of its own fields.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Group {
    /// The field's key in the map that holds it.
    pub(crate) key: String,
    /// The column it was: the start of its columns' names.
    pub(crate) name: String,
    /// The flattened field that holds it, if any.
    pub(crate) parent: Option<usize>,
    /// Whether it may be left out or null in the map that holds it.
    pub(crate) optional: bool,
    /// What a record that leaves it out holds.
    pub(crate) default: Option<guatiao::Value>,
}

/// A field of a record or of a flattened field: a column, or a flattened field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Column(usize),
    Group(usize),
}

impl Def {
    /// The fields of `container` (the record when `None`), in the order of their columns.
    pub(crate) fn slots(&self, container: Option<usize>) -> Vec<Slot> {
        let mut slots = Vec::new();
        for (index, column) in self.columns.iter().enumerate() {
            if !column.in_model {
                continue;
            }
            if column.group == container {
                slots.push(Slot::Column(index));
                continue;
            }
            let mut group = column.group;
            while let Some(current) = group {
                if self.groups[current].parent == container {
                    if !slots.contains(&Slot::Group(current)) {
                        slots.push(Slot::Group(current));
                    }
                    break;
                }
                group = self.groups[current].parent;
            }
        }
        slots
    }

    /// The field `key` of `container` (the record when `None`).
    pub(crate) fn slot(&self, container: Option<usize>, key: &str) -> Option<Slot> {
        self.columns
            .iter()
            .position(|column| column.in_model && column.group == container && column.key == key)
            .map(Slot::Column)
            .or_else(|| {
                self.groups
                    .iter()
                    .position(|group| group.parent == container && group.key == key)
                    .map(Slot::Group)
            })
    }

    /// The key of `slot` in the map that holds it.
    pub(crate) fn slot_key(&self, slot: Slot) -> &str {
        match slot {
            Slot::Column(index) => &self.columns[index].key,
            Slot::Group(group) => &self.groups[group].key,
        }
    }

    /// A column that is never empty when `group` is there: what tells a row holds it.
    pub(crate) fn marker(&self, group: usize) -> Option<usize> {
        self.slots(Some(group))
            .into_iter()
            .find_map(|slot| match slot {
                Slot::Column(index) if !self.columns[index].optional => Some(index),
                Slot::Group(inner) if !self.groups[inner].optional => self.marker(inner),
                _ => None,
            })
    }

    /// Whether a row of `cells` holds `group`, the field that holds it being there.
    pub(crate) fn present(&self, group: usize, cells: &[Value]) -> bool {
        !self.groups[group].optional
            || self
                .marker(group)
                .is_some_and(|index| cells[index] != Value::Null)
    }

    /// Whether the column at `index` is inside a flattened field that may be left out.
    pub(crate) fn in_optional_group(&self, index: usize) -> bool {
        let mut group = self.columns[index].group;
        while let Some(current) = group {
            if self.groups[current].optional {
                return true;
            }
            group = self.groups[current].parent;
        }
        false
    }
}

/// Replaces the column `name` of `def`, a nested map of fixed fields, with a column per field.
pub(crate) fn flatten(def: &mut Def, name: &str) -> Result<(), String> {
    let at = def
        .position(name)
        .ok_or_else(|| format!("flatten names column {name}, which it lacks"))?;
    let column = def.columns[at].clone();
    if !column.in_model {
        return Err(format!(
            "column {name} is a key outside the record, not a field to flatten"
        ));
    }
    let schema = column
        .nested
        .as_ref()
        .and_then(SchemaRef::new)
        .ok_or_else(|| {
            format!(
                "column {name} is not a map of fixed fields: a list, a map whose keys are data and \
             a union stay one column"
            )
        })?;
    let group = def.groups.len();
    let mut made = Vec::new();
    for field in schema.fields() {
        let mut sub = column_of(field);
        sub.name = format!("{name}_{}", field.key());
        sub.group = Some(group);
        sub.nullable = sub.optional || column.nullable;
        check_column(&sub.name)?;
        let taken = def
            .columns
            .iter()
            .enumerate()
            .any(|(index, other)| index != at && other.name.eq_ignore_ascii_case(&sub.name))
            || made
                .iter()
                .any(|other: &super::table::Column| other.name.eq_ignore_ascii_case(&sub.name));
        if taken {
            return Err(format!(
                "flattening {name} makes column {}, which another column is named",
                sub.name
            ));
        }
        made.push(sub);
    }
    if made.is_empty() {
        return Err(format!("column {name} is a map with no fields to flatten"));
    }
    def.groups.push(Group {
        key: column.key.clone(),
        name: name.to_owned(),
        parent: column.group,
        optional: column.optional,
        default: column.default.clone(),
    });
    let added = made.len() - 1;
    def.columns.splice(at..=at, made);
    // A nested column is in no key and no index, so only the positions after it move.
    let indexes = def
        .indexes
        .iter_mut()
        .flat_map(|index| index.columns.iter_mut());
    for position in def.key.iter_mut().chain(indexes) {
        if *position > at {
            *position += added;
        }
    }
    let mut current = Some(group);
    while let Some(inner) = current {
        if def.groups[inner].optional && def.marker(inner).is_none() {
            return Err(format!(
                "field {} may be left out, and none of its fields is always there to tell a row \
                 holds it: it stays one column",
                def.groups[inner].name
            ));
        }
        current = def.groups[inner].parent;
    }
    Ok(())
}
