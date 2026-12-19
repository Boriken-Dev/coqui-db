// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The instants inside a nested field, found from its schema, and the same truncation to the
//! microsecond a timestamp column has, so flattening a field never changes what it holds.

use guatiao::schema::KindRef as Kind;
use guatiao::{List, Map, Timestamp, TryAsMut, TryAsRef, Value};

use super::row::reads_back;

/// Where a nested value holds instants: a `string` of `format: date-time`, as a guatiao
/// `Timestamp` describes itself, reached through fields, list items, map values, tuple positions
/// and the arms of a tagged variant. Inside an untagged union a value is kept as given.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Instants {
    /// The value is an instant.
    Here,
    /// Fields of a map, by key.
    Fields(Vec<(String, Instants)>),
    /// Each item of a list.
    Items(Box<Instants>),
    /// Each value of a map whose keys are data.
    Values(Box<Instants>),
    /// Positions of a tuple.
    Positions(Vec<(usize, Instants)>),
    /// The fields of each arm of a variant, by the value its tag holds.
    Arms(String, Vec<(String, Instants)>),
}

impl Instants {
    /// Where a value of `kind` holds instants, or `None` when it holds none.
    pub(crate) fn of(kind: Kind<'_>) -> Option<Self> {
        Self::within(kind, 0)
    }

    fn within(kind: Kind<'_>, depth: usize) -> Option<Self> {
        // A schema deeper than this is one that refers to itself; past it nothing is searched.
        if depth > 64 {
            return None;
        }
        let fields = |fields: &mut dyn Iterator<Item = (String, Kind<'_>)>| {
            let found: Vec<(String, Instants)> = fields
                .filter_map(|(key, kind)| Some((key, Self::within(kind, depth + 1)?)))
                .collect();
            (!found.is_empty()).then_some(found)
        };
        match kind {
            Kind::Str {
                format: Some("date-time"),
                ..
            } => Some(Self::Here),
            Kind::Map(_) => fields(
                &mut kind
                    .fields()
                    .map(|field| (field.key().to_owned(), field.kind())),
            )
            .map(Self::Fields),
            Kind::MapOf(_) => {
                Self::within(kind.values(), depth + 1).map(|inner| Self::Values(Box::new(inner)))
            }
            Kind::List { .. } => {
                Self::within(kind.items(), depth + 1).map(|inner| Self::Items(Box::new(inner)))
            }
            Kind::Tuple(_) => {
                let found: Vec<(usize, Instants)> = kind
                    .positions()
                    .enumerate()
                    .filter_map(|(at, kind)| Some((at, Self::within(kind, depth + 1)?)))
                    .collect();
                (!found.is_empty()).then_some(Self::Positions(found))
            }
            Kind::Variant { tag, .. } => {
                let arms: Vec<(String, Instants)> = kind
                    .arms()
                    .filter_map(|arm| {
                        let found = fields(
                            &mut arm
                                .fields()
                                .map(|field| (field.key().to_owned(), field.kind())),
                        )?;
                        Some((arm.value().to_owned(), Self::Fields(found)))
                    })
                    .collect();
                (!arms.is_empty()).then(|| Self::Arms(tag.to_owned(), arms))
            }
            _ => None,
        }
    }

    /// Truncates each instant in `value` to its microsecond, as a timestamp column keeps it, or
    /// answers the first one a timestamp column could not read back. A value of another shape
    /// than the schema says is left as it is.
    pub(crate) fn truncate(&self, value: &mut Value) -> Result<(), Timestamp> {
        match self {
            Self::Here => {
                let at = TryAsRef::<str>::try_as_ref(value)
                    .and_then(|text| text.parse::<Timestamp>().ok());
                if let Some(at) = at {
                    if !reads_back(at) {
                        return Err(at);
                    }
                    if at.nanoseconds() % 1000 != 0
                        && let Ok(truncated) =
                            Timestamp::from_unix(at.seconds(), at.nanoseconds() / 1000 * 1000)
                    {
                        *value = Value::from(truncated.to_string());
                    }
                }
            }
            Self::Fields(fields) => {
                if let Some(map) = TryAsMut::<Map>::try_as_mut(value) {
                    for (key, inner) in fields {
                        if let Some(value) = map.get_mut(key) {
                            inner.truncate(value)?;
                        }
                    }
                }
            }
            Self::Items(inner) => {
                if let Some(list) = TryAsMut::<List>::try_as_mut(value) {
                    for value in list.iter_mut() {
                        inner.truncate(value)?;
                    }
                }
            }
            Self::Values(inner) => {
                if let Some(map) = TryAsMut::<Map>::try_as_mut(value) {
                    for (_, value) in map.iter_mut() {
                        inner.truncate(value)?;
                    }
                }
            }
            Self::Positions(positions) => {
                if let Some(list) = TryAsMut::<List>::try_as_mut(value) {
                    for (at, inner) in positions {
                        if let Some(value) = list.get_mut(*at) {
                            inner.truncate(value)?;
                        }
                    }
                }
            }
            Self::Arms(tag, arms) => {
                let chosen = TryAsRef::<Map>::try_as_ref(value)
                    .and_then(|map| map.get(tag))
                    .and_then(|tag| TryAsRef::<str>::try_as_ref(tag))
                    .and_then(|chosen| arms.iter().find(|(arm, _)| arm == chosen));
                if let Some((_, inner)) = chosen {
                    inner.truncate(value)?;
                }
            }
        }
        Ok(())
    }
}
