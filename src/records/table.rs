// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A table of records: its name, its key, its indexes, and the columns its schema maps to.

use core::fmt;
use core::marker::PhantomData;

use guatiao::schema::{FieldRef, KindRef as Kind, SchemaRef};

use super::filter::{Filter, Node};
use super::flat::{self, Group};
use super::row;
use super::vector::Vector;
use crate::error::{Error, Result};
use crate::value::Value;

/// The longest name a column, table or index may have: PostgreSQL cuts longer ones short.
const LONGEST_NAME: usize = 63;

/// The column this crate keeps in every table: the revision of the row's last write. A
/// [`Filter`](super::Filter) and an [`Order`](super::Order) name it like any other column.
pub const REVISION: &str = "coqui_db_revision";

/// The start of every name this crate keeps for itself, as a table or a column.
pub(crate) const RESERVED: &str = "coqui_db_";

/// What a column holds, whatever store keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColumnKind {
    /// A whole number of 64 bits: a schema's `integer`.
    Int,
    /// A double-precision number: a schema's `number`.
    Real,
    /// UTF-8 text: a schema's `string`, or an enumeration of strings.
    Text,
    /// Bytes: a schema's `bytes`.
    Bytes,
    /// True or false: a schema's `boolean`.
    Bool,
    /// An instant in the store's own type, to the microsecond, 0000 to 9999 on both:
    /// `timestamptz` on PostgreSQL, and on SQLite an `INTEGER` of microseconds since
    /// 1970-01-01T00:00:00Z, with a CHECK holding it to that range, which its date functions
    /// read as `"at" / 1e6, 'unixepoch'`. A field of `format: date-time` is one when
    /// [`Table::native_timestamp`] names it. A finer instant is floored to its microsecond
    /// when written ([`floor_microseconds`](super::floor_microseconds)).
    Timestamp,
    /// Any other shape (a struct, a list, a map, a union, any value), kept as one column of
    /// bytes in guatiao's wire encoding. An instant inside it is kept whole.
    Nested,
    /// An instant as POSIX's `timespec` keeps one, exact to the nanosecond and the same on every
    /// store: the column of the field's name holds whole seconds since 1970-01-01T00:00:00Z
    /// (negative before it), a whole number of 64 bits, and the column `<name>_nsec` beside it
    /// the nanoseconds after them, an `INTEGER` held to 0 to 999 999 999 by a CHECK. A
    /// `string` of `format: date-time`, which
    /// is how a guatiao `Timestamp` describes itself, is one unless
    /// [`Table::native_timestamp`] says otherwise.
    TimeSpec,
    /// A list of numbers of one length, searched by distance: [`Table::vector`] makes a
    /// `Nested` list of a schema's `number`s one. On every store it is the numbers as
    /// little-endian `f32`s one after another, four bytes each, in a column of bytes with a
    /// CHECK of its length.
    Vector,
}

impl ColumnKind {
    /// What a message calls a column read and written whole, never compared or sorted by, for
    /// the kinds that are.
    pub(crate) fn whole(self) -> Option<&'static str> {
        match self {
            Self::Nested => Some("nested"),
            Self::Vector => Some("vector"),
            _ => None,
        }
    }
}

/// One column of a table: a field of the record's schema, or a key column the caller named.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub(crate) name: String,
    /// The field's key in the map that holds it: the record, or a flattened field.
    pub(crate) key: String,
    pub(crate) kind: ColumnKind,
    /// Whether the column may be empty, its flattened field left out or null included.
    pub(crate) nullable: bool,
    /// Whether the field may be left out or null in the map that holds it.
    pub(crate) optional: bool,
    pub(crate) default: Option<guatiao::Value>,
    pub(crate) in_model: bool,
    pub(crate) assigned: bool,
    /// The flattened field that holds it, as a position in [`Def::groups`].
    pub(crate) group: Option<usize>,
    /// For a nested field that is a map of fixed fields, its schema: what flattening reads.
    pub(crate) nested: Option<guatiao::Value>,
    /// Whether the field is a list of numbers, which may be declared a vector.
    pub(crate) numbers: bool,
    pub(crate) vector: Option<Vector>,
}

impl Column {
    /// The column's name: the field's key in the schema; for a field of a flattened one,
    /// `<column>_<field>` (see [`Table::flatten`]).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the column holds.
    #[must_use]
    pub fn kind(&self) -> ColumnKind {
        self.kind
    }

    /// Whether the column may be empty: a field that accepts null, or that may be left out and
    /// has no default, or one inside a flattened field that may be.
    #[must_use]
    pub fn is_nullable(&self) -> bool {
        self.nullable
    }

    /// The field's default, which a row that leaves the field out takes, and which fills the
    /// rows a store held before the column was added.
    #[must_use]
    pub fn default(&self) -> Option<&guatiao::Value> {
        self.default.as_ref()
    }

    /// Whether the column is a field of the record, rather than a key column the caller named.
    #[must_use]
    pub fn is_field(&self) -> bool {
        self.in_model
    }

    /// Whether the column is a key whose value the database assigns, made by
    /// [`Table::assigned_key`] beside the record or [`Table::assigned_key_field`] in it.
    #[must_use]
    pub fn is_assigned(&self) -> bool {
        self.assigned
    }

    /// The length and distance of a vector column; `None` for any other.
    #[must_use]
    pub fn vector(&self) -> Option<Vector> {
        self.vector
    }
}

/// The columns a record's schema maps to, one per field in the schema's order.
///
/// A pure function of the schema, the same for every store: what SQL calls each kind is
/// decided by the store, never here.
pub(crate) fn columns_of(schema: SchemaRef<'_>) -> Vec<Column> {
    schema.fields().map(column_of).collect()
}

pub(crate) fn column_of(field: FieldRef<'_>) -> Column {
    let kind = match field.kind() {
        Kind::Bool => ColumnKind::Bool,
        Kind::Int { .. } => ColumnKind::Int,
        Kind::Float { .. } => ColumnKind::Real,
        Kind::Str {
            format: Some("date-time"),
            ..
        } => ColumnKind::TimeSpec,
        Kind::Str { .. } => ColumnKind::Text,
        Kind::Enum(_) if field.declared_type() == Some("string") => ColumnKind::Text,
        Kind::Bytes => ColumnKind::Bytes,
        _ => ColumnKind::Nested,
    };
    let nested = match (kind, field.kind()) {
        (ColumnKind::Nested, Kind::Map(schema)) => Some(schema.clone()),
        _ => None,
    };
    let numbers = matches!(field.kind().items(), Kind::Float { .. });
    let default = field.default().cloned();
    let optional = field.is_nullable() || (!field.is_required() && default.is_none());
    Column {
        name: field.key().to_owned(),
        key: field.key().to_owned(),
        kind,
        nullable: optional,
        optional,
        default,
        in_model: true,
        assigned: false,
        group: None,
        nested,
        numbers,
        vector: None,
    }
}

/// What a table is, with no row type: what a store and a schema keep.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Def {
    pub(crate) name: String,
    /// The key columns the caller named first, then the record's fields in the schema's order.
    pub(crate) columns: Vec<Column>,
    /// The key, as positions in `columns`, in the order it was named.
    pub(crate) key: Vec<usize>,
    pub(crate) indexes: Vec<Index>,
    /// The flattened fields, each after the one that holds it.
    pub(crate) groups: Vec<Group>,
    /// The unique constraints outside the key, in the order declared.
    pub(crate) uniques: Vec<Unique>,
    /// The text, bounds and hash indexes, in the order declared.
    pub(crate) declared: Vec<Declared>,
}

/// How a text index reads the words of its column; [`Filter::matches`] finds them.
///
/// Neither stems, drops stop words nor folds diacritics: `café` and `cafe` are two words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TextSearch {
    /// The column holds words as [`Words::split`](super::Words::split) makes them, one space
    /// between each: what is written is what is matched, the same on every store. SQLite keeps
    /// them in FTS5 with its `ascii` tokenizer, which splits on the spaces only and keeps every
    /// other character; PostgreSQL in a GIN index of `string_to_array(column, ' ')`. A column
    /// holding anything else (punctuation, upper case, two spaces) is matched otherwise on each
    /// store, and a word over 2047 bytes that `split` would have dropped is kept and never found.
    Words,
    /// The column holds free text, which each store splits itself: SQLite's FTS5 `unicode61`
    /// tokenizer with `remove_diacritics 0`, and PostgreSQL's `to_tsvector('simple', column)`.
    /// They agree with [`Words::split`](super::Words::split) on words of letters and digits
    /// separated by spaces and punctuation; they differ at what each store's parser reads as one
    /// token (`foo-bar`, `3.14` and `x²` on PostgreSQL), and at characters SQLite's Unicode
    /// tables do not class as letters.
    Simple,
}

/// The four columns of a table that hold a box: [`Table::bounds_index`] indexes them, and
/// [`Filter::within`] and [`Filter::intersects`] compare an [`Area`] with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds<'a> {
    /// The column of the box's least x.
    pub min_x: &'a str,
    /// The column of the box's greatest x.
    pub max_x: &'a str,
    /// The column of the box's least y.
    pub min_y: &'a str,
    /// The column of the box's greatest y.
    pub max_y: &'a str,
}

/// A box an [`Area`] filter compares a table's bounds with, its edges included.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    /// The least x.
    pub min_x: f64,
    /// The greatest x.
    pub max_x: f64,
    /// The least y.
    pub min_y: f64,
    /// The greatest y.
    pub max_y: f64,
}

/// A text, bounds or hash index a table declares.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Declared {
    Text {
        column: String,
        search: TextSearch,
        only: Option<Node>,
    },
    /// The columns of the least x, greatest x, least y and greatest y.
    Bounds([String; 4]),
    Hash(String),
}

impl Declared {
    /// What a message calls it.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn what(&self) -> String {
        match self {
            Self::Text { column, .. } => format!("the text index on {column}"),
            Self::Bounds(_) => "the bounds index".to_owned(),
            Self::Hash(column) => format!("the hash index on {column}"),
        }
    }
}

impl Def {
    /// The text index on `column`, if the table declares one.
    pub(crate) fn text_index(&self, column: &str) -> Option<&Declared> {
        self.declared
            .iter()
            .find(|declared| matches!(declared, Declared::Text { column: c, .. } if c == column))
    }

    /// The bounds index's columns, if the table declares one.
    pub(crate) fn bounds(&self) -> Option<&[String; 4]> {
        self.declared.iter().find_map(|declared| match declared {
            Declared::Bounds(columns) => Some(columns),
            _ => None,
        })
    }

    /// Whether the key is one whole number, which a derived index names its rows by.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn integer_key(&self) -> Option<usize> {
        match self.key[..] {
            [index] if self.columns[index].kind == ColumnKind::Int => Some(index),
            _ => None,
        }
    }
}

impl Def {
    /// The position of the column `name`.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }

    /// The position of the record field `name`.
    pub(crate) fn field(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.in_model && column.name == name)
    }

    /// Whether the column at `index` is part of the key.
    pub(crate) fn is_key(&self, index: usize) -> bool {
        self.key.contains(&index)
    }

    /// The position of the key column the database assigns, if the table has one.
    pub(crate) fn assigned(&self) -> Option<usize> {
        self.columns.iter().position(|column| column.assigned)
    }

    /// The position of `from`'s key column whose value a copy into this table takes across by
    /// position: when both keys are one whole number and either is assigned, wherever each
    /// keeps it, in the record or beside it.
    pub(crate) fn kept_key_from(&self, from: &Def) -> Option<usize> {
        let single_int = |def: &Def| match def.key[..] {
            [index] if def.columns[index].kind == ColumnKind::Int => Some(index),
            _ => None,
        };
        let assigned = from.assigned().is_some() || self.assigned().is_some();
        match (single_int(from), single_int(self)) {
            (Some(old), Some(_)) if assigned => Some(old),
            _ => None,
        }
    }
}

/// A unique constraint outside the key: its name, as the database calls it, and its columns by
/// name, resolved when the table is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unique {
    pub(crate) name: String,
    pub(crate) columns: Vec<String>,
}

impl Def {
    /// The SQL columns that keep the columns `names` (an index's or a unique's, each known when
    /// the table was checked), in order: an instant's two for a `TimeSpec`, and [`REVISION`]
    /// for itself.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn stored_columns(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .flat_map(|name| match self.position(name) {
                Some(index) => sql_columns(&self.columns[index]),
                None => vec![name.clone()],
            })
            .collect()
    }

    /// The unique constraint named `name`, if the table declares one.
    pub(crate) fn unique(&self, name: &str) -> Option<&Unique> {
        self.uniques.iter().find(|unique| unique.name == name)
    }
}

/// An index of a table: its columns by name, [`REVISION`] among them or not, and for a partial
/// one the rows it holds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Index {
    pub(crate) columns: Vec<String>,
    pub(crate) only: Option<Node>,
    /// The columns that run from high to low.
    pub(crate) descending: Vec<String>,
}

/// A table of records of type `T`: its name, its key and its indexes, with the columns `T`'s
/// schema maps to.
///
/// Made with [`Table::new`] for a Rust type or [`Table::from_schema`] for a schema known at run
/// time, then given its key (fields of the record with [`key`](Self::key), or columns of the
/// caller's with [`key_column`](Self::key_column)) and indexes. A mistake (a name that cannot be
/// a column, a key field the record lacks) is kept and reported as `Usage` by
/// [`RecordSchemaBuilder::build`](crate::records::RecordSchemaBuilder::build).
#[must_use]
pub struct Table<T = guatiao::Value> {
    pub(crate) def: Def,
    pub(crate) error: Option<String>,
    row: PhantomData<fn() -> T>,
}

impl<T> Clone for Table<T> {
    fn clone(&self) -> Self {
        Self {
            def: self.def.clone(),
            error: self.error.clone(),
            row: PhantomData,
        }
    }
}

impl<T> fmt::Debug for Table<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Table")
            .field("name", &self.def.name)
            .field("columns", &self.def.columns)
            .field("key", &self.def.key)
            .finish_non_exhaustive()
    }
}

impl Table {
    /// The table `name` of records of type `T`, whose columns are `T`'s fields.
    pub fn new<T: guatiao::Schema>(name: &str) -> Table<T> {
        match T::schema() {
            Ok(schema) => match SchemaRef::new(&schema) {
                Some(schema) => Table::make(name, schema),
                None => Table::refused(name, "the record type's schema is not a map".to_owned()),
            },
            Err(error) => Table::refused(
                name,
                format!("the record type's schema could not be built: {error}"),
            ),
        }
    }

    /// The table `name` of records described by `schema`, a schema known only at run time:
    /// its rows cross as [`guatiao::Value`] maps.
    pub fn from_schema(name: &str, schema: SchemaRef<'_>) -> Table {
        Table::make(name, schema)
    }
}

impl<T> Table<T> {
    fn refused(name: &str, reason: String) -> Self {
        Self {
            def: Def {
                name: name.to_owned(),
                columns: Vec::new(),
                key: Vec::new(),
                indexes: Vec::new(),
                groups: Vec::new(),
                uniques: Vec::new(),
                declared: Vec::new(),
            },
            error: Some(format!("table {name}: {reason}")),
            row: PhantomData,
        }
    }

    fn make(name: &str, schema: SchemaRef<'_>) -> Self {
        let root = FieldRef::new("", schema.as_value()).map(|field| field.kind());
        if !matches!(root, Some(Kind::Map(_))) {
            return Self::refused(
                name,
                "a record's schema is an object with properties".to_owned(),
            );
        }
        let mut table = Self {
            def: Def {
                name: name.to_owned(),
                columns: columns_of(schema),
                key: Vec::new(),
                indexes: Vec::new(),
                groups: Vec::new(),
                uniques: Vec::new(),
                declared: Vec::new(),
            },
            error: None,
            row: PhantomData,
        };
        if let Err(reason) = check_name("a table", name) {
            table.fail(reason);
        } else if name.to_ascii_lowercase().starts_with(RESERVED) {
            table.fail(format!("a table's name may not start with {RESERVED}"));
        }
        let names: Vec<String> = table.def.columns.iter().map(|c| c.name.clone()).collect();
        for (index, column) in names.iter().enumerate() {
            if let Err(reason) = check_column(column) {
                table.fail(reason);
            }
            // SQLite compares names with no regard to case, quoted or not.
            if names[..index]
                .iter()
                .any(|n| n.eq_ignore_ascii_case(column))
            {
                table.fail(format!("two fields are named {column} but for case"));
            }
        }
        table
    }

    fn fail(&mut self, reason: String) {
        if self.error.is_none() {
            self.error = Some(format!("table {}: {reason}", self.def.name));
        }
    }

    /// The fields of the record that make the key, in order, after any named before.
    pub fn key(mut self, fields: &[&str]) -> Self {
        for field in fields {
            match self.def.field(field) {
                Some(index) => self.add_key(index),
                None => self.fail(format!("the record has no field {field} to key on")),
            }
        }
        self
    }

    /// A key column outside the record, named and typed by the caller, after any key named
    /// before: [`ColumnKind::Int`], [`Text`](ColumnKind::Text), [`Bytes`](ColumnKind::Bytes) or
    /// [`TimeSpec`](ColumnKind::TimeSpec) or [`Timestamp`](ColumnKind::Timestamp). Its value is
    /// given beside the record, as part of the key: an instant's as an RFC 3339 date-time in a
    /// [`Value::Text`], which `Value::from` makes of a guatiao `Timestamp`.
    pub fn key_column(self, name: &str, kind: ColumnKind) -> Self {
        self.outside_key(name, kind, false)
    }

    /// The whole key: a column `name` outside the record, a whole number the database assigns
    /// to each row [`RecordTx::insert_assigned`](crate::records::RecordTx::insert_assigned)
    /// adds, in the order the rows are added and never one a row had before, even one deleted
    /// or given explicitly. A row written with its key given (`insert_at`, `put_at`) keeps it,
    /// and the keys assigned after it are greater. On PostgreSQL the column is an identity
    /// (`GENERATED BY DEFAULT AS IDENTITY`), on SQLite an `INTEGER PRIMARY KEY AUTOINCREMENT`.
    /// A field of the record by that name is refused:
    /// [`assigned_key_field`](Self::assigned_key_field) keeps the key in the record.
    pub fn assigned_key(self, name: &str) -> Self {
        self.outside_key(name, ColumnKind::Int, true)
    }

    /// The whole key: the record's own field `field`, a whole number the database assigns as it
    /// does an [`assigned_key`](Self::assigned_key), kept in the record rather than beside it.
    ///
    /// The field is the key column, so nothing is stored twice, and a record reads back whole:
    /// [`RecordTx::get`](crate::records::RecordTx::get) and `find` read the key into the field.
    /// 0 marks a record the database has not given its key:
    /// [`RecordTx::insert_assigned`](crate::records::RecordTx::insert_assigned) takes a record
    /// whose field is 0 or left out, and refuses any other value; `insert`, `put`, `insert_at`
    /// and `put_at` take the key from the field, keep it, and refuse 0, and the keys assigned
    /// after a key given are greater. The field is an integer of the record itself, neither
    /// nullable nor inside a flattened field (`Usage` at build otherwise).
    pub fn assigned_key_field(mut self, field: &str) -> Self {
        let Some(index) = self.def.field(field) else {
            if self.def.groups.iter().any(|group| group.name == field) {
                self.fail(format!(
                    "field {field} is flattened, and an assigned key is an integer field"
                ));
            } else {
                self.fail(format!("the record has no field {field} to key on"));
            }
            return self;
        };
        let column = &self.def.columns[index];
        if column.group.is_some() {
            self.fail(format!(
                "field {field} is inside a flattened field, and an assigned key is a field of the \
                 record itself"
            ));
        } else if column.kind != ColumnKind::Int {
            self.fail(format!(
                "field {field} is not an integer, which an assigned key is"
            ));
        } else {
            self.def.columns[index].assigned = true;
            self.add_key(index);
        }
        self
    }

    fn outside_key(mut self, name: &str, kind: ColumnKind, assigned: bool) -> Self {
        if let Err(reason) = check_column(name) {
            self.fail(reason);
            return self;
        }
        if let Some(column) = self
            .def
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
        {
            let reason = if assigned && column.in_model {
                format!(
                    "a key column {name} would repeat the record's field {}: \
                     assigned_key_field makes a field the assigned key",
                    column.name
                )
            } else {
                format!("a key column {name} would repeat a column")
            };
            self.fail(reason);
            return self;
        }
        let at = self.def.columns.iter().filter(|c| !c.in_model).count();
        self.def.columns.insert(
            at,
            Column {
                name: name.to_owned(),
                key: name.to_owned(),
                kind,
                nullable: false,
                optional: false,
                default: None,
                in_model: false,
                assigned,
                group: None,
                nested: None,
                numbers: false,
                vector: None,
            },
        );
        for key in &mut self.def.key {
            if *key >= at {
                *key += 1;
            }
        }
        self.add_key(at);
        self
    }

    fn add_key(&mut self, index: usize) {
        let column = &self.def.columns[index];
        let name = column.name.clone();
        if !matches!(
            column.kind,
            ColumnKind::Int
                | ColumnKind::Text
                | ColumnKind::Bytes
                | ColumnKind::Timestamp
                | ColumnKind::TimeSpec
        ) {
            self.fail(format!(
                "key column {name} is not an integer, text, bytes or an instant"
            ));
        } else if column.nullable {
            self.fail(format!("key column {name} may be empty"));
        } else if self.def.key.contains(&index) {
            self.fail(format!("key column {name} is named twice"));
        } else {
            self.def.key.push(index);
        }
    }

    /// Keeps the nested field `column`, a map of fixed fields, as a column per field rather than
    /// one column of bytes, so a filter, an order and an index can name each.
    ///
    /// Each field of the map becomes the column `<column>_<field>`, of the kind and nullability
    /// it would have as a field of the record, in the map's order and in the place `column` had;
    /// the names are stable and SQL may read them. A field of the map that is itself a map of
    /// fixed fields stays one column of bytes until flattened by its own name
    /// (`flatten("shape").flatten("shape_live")` makes `shape_live_<field>`). A list, a map whose
    /// keys are data, a union and a tagged enumeration stay one column. When `column` may be left
    /// out or null, one of its fields must always be there when it is (a field neither optional nor
    /// nullable, or with a default): a row whose such column is empty has `column` left out. The
    /// record reads and writes as before: only the columns change.
    ///
    /// Turning flattening on or off for a field a store already holds changes the columns: the
    /// store refuses the schema (`SchemaLacking`) until a [`Step::copy`](super::Step::copy) from
    /// the table as it was moves the rows.
    pub fn flatten(mut self, column: &str) -> Self {
        if let Err(reason) = flat::flatten(&mut self.def, column) {
            self.fail(reason);
        }
        self
    }

    /// Keeps the instant column `column`, a [`TimeSpec`](ColumnKind::TimeSpec) unless named
    /// here, in the store's own type instead: a [`Timestamp`](ColumnKind::Timestamp), to the
    /// microsecond, which SQL tools and the store's date functions read as a time. A finer
    /// instant is floored to its microsecond when written. A column of a flattened field is
    /// named as flattening names it, so this comes after [`flatten`](Self::flatten). Changing a
    /// column's kind a store already holds changes its columns: the store refuses the schema
    /// (`SchemaLacking`) until a [`Step::copy`](super::Step::copy) moves the rows.
    pub fn native_timestamp(mut self, column: &str) -> Self {
        match self.def.position(column) {
            Some(index)
                if matches!(
                    self.def.columns[index].kind,
                    ColumnKind::TimeSpec | ColumnKind::Timestamp
                ) =>
            {
                self.def.columns[index].kind = ColumnKind::Timestamp;
            }
            Some(_) => self.fail(format!(
                "native_timestamp names column {column}, which is not an instant"
            )),
            None => self.fail(format!(
                "native_timestamp names column {column}, which it lacks"
            )),
        }
        self
    }

    /// Keeps the field `column`, a list of numbers (`Vec<f32>`, `Vec<f64>`), as a vector of
    /// `vector`'s length, which [`RecordTx::nearest`](crate::records::RecordTx::nearest)
    /// searches by its distance.
    ///
    /// The column holds each number as a little-endian `f32`, on every store the same bytes, and
    /// a list written is refused (`InvalidData`, naming the table, the key and the column) unless
    /// it has that length, each number is finite as an `f32` and, for
    /// [`Distance::Cosine`](super::Distance::Cosine), one is not zero. A number is rounded to
    /// the nearest `f32` and otherwise kept as given, never scaled. A field that may be left out
    /// or null is a column that may be empty, and an empty one is near nothing. Refused when the
    /// table is checked (`Usage`): a length of 0 or over [`Vector::LONGEST`], a field that is not
    /// a list of numbers, and a default that is no such vector. No key, index or unique
    /// constraint names one, and a filter only by [`Filter::is_null`] and [`Filter::not_null`].
    ///
    /// A column of a flattened field is named as flattening names it, so this comes after
    /// [`flatten`](Self::flatten). Making a list a store already holds a vector, or changing a
    /// vector's length, changes the column: the store refuses the schema (`SchemaLacking`) until
    /// a [`Step::copy`](super::Step::copy) from the table as it was moves the rows.
    ///
    /// The vector is in the row, so reading other rows' other columns passes over it: a table
    /// often read without its vectors is faster with them in a table of their own.
    pub fn vector(mut self, column: &str, vector: Vector) -> Self {
        let Some(index) = self.def.position(column) else {
            self.fail(format!("vector names column {column}, which it lacks"));
            return self;
        };
        if !self.def.columns[index].numbers {
            self.fail(format!(
                "vector names column {column}, which is not a list of numbers"
            ));
        } else if vector.length() == 0 || vector.length() > Vector::LONGEST {
            self.fail(format!(
                "vector column {column} holds 1 to {} numbers, not {}",
                Vector::LONGEST,
                vector.length()
            ));
        } else {
            let made = &mut self.def.columns[index];
            made.kind = ColumnKind::Vector;
            made.vector = Some(vector);
            if let Some(reason) = row::default_refused(&self.def, index) {
                self.fail(format!("a default: {reason}"));
            }
        }
        self
    }

    /// No two rows hold the same values in `columns`, in order: a unique constraint outside the
    /// key, which the database calls `name`.
    ///
    /// Three forms are taken: one nullable column, whose empty values never collide, so many rows
    /// may leave it empty; one column that may not be empty; several columns, none of which may
    /// be empty. [`REVISION`] may be among them: every write of one transaction stamps the same
    /// revision. Refused when the table is checked (`Usage`): a nullable column among several, a
    /// nested or vector column, columns that hold the whole key (unique already), a column the
    /// table lacks, a name given twice in one schema, or one starting with `coqui_db_`.
    ///
    /// PostgreSQL keeps it as a constraint (`ALTER TABLE … ADD CONSTRAINT name UNIQUE (…)`),
    /// SQLite as a unique index of that name; either is an index a query on its leading columns
    /// uses. A write that would break it is `Conflict`, the transaction left usable, with
    /// [`Error::constraint`](crate::Error::constraint) answering `name`. A store that holds the
    /// table without it refuses the schema (`SchemaLacking`) until
    /// [`Step::add_unique`](super::Step::add_unique) makes it, unless the table holds one of the
    /// same columns under another name, which is taken and renamed. On PostgreSQL a value in it
    /// is held to what one index entry takes, about 2.7 kB: a longer one fails with the
    /// database's error.
    pub fn unique(mut self, name: &str, columns: &[&str]) -> Self {
        if let Err(reason) = check_name("a unique constraint", name) {
            self.fail(reason);
        } else if name.to_ascii_lowercase().starts_with(RESERVED) {
            self.fail(format!(
                "a unique constraint's name may not start with {RESERVED}"
            ));
        } else if self
            .def
            .uniques
            .iter()
            .any(|unique| unique.name.eq_ignore_ascii_case(name))
        {
            self.fail(format!("unique constraint {name} is declared twice"));
        } else {
            self.def.uniques.push(Unique {
                name: name.to_owned(),
                columns: columns.iter().map(|&column| column.to_owned()).collect(),
            });
        }
        self
    }

    /// An index on `columns`, in order. A nested or vector column cannot be indexed; [`REVISION`]
    /// can, so a page ordered by revision past a cursor (`.index(&["to", REVISION, "id"])` for
    /// one addressee's) reads the index rather than sorting the table.
    pub fn index(self, columns: &[&str]) -> Self {
        self.add_index(columns, None, &[])
    }

    /// An index on `columns` in which those `descending` names run from high to low: what a query
    /// ordered by them in those directions reads in order, stopping at its limit, where an
    /// ascending index would be read backwards only when every column of the order is reversed
    /// (a claim by `priority` descending then `id` ascending needs
    /// `.index_ordered(&["state", "priority", "id"], &["priority"])`). Two indexes on the same columns
    /// in other directions are two indexes.
    pub fn index_ordered(self, columns: &[&str], descending: &[&str]) -> Self {
        self.add_index(columns, None, descending)
    }

    /// An index on `columns` of only the rows `only` answers: a partial index, smaller than a
    /// whole one, which a query whose conditions include `only`'s can use.
    ///
    /// `only` is a filter of this table as [`Filter`] describes it, written into the index as
    /// SQL with its values in place (a number that is not finite is refused);
    /// a filter comparing with a query ([`Filter::in_query`], [`Filter::in_select`]) and a
    /// cursor ([`Filter::past`]) are refused. `columns` may name [`REVISION`], as for
    /// [`index`](Self::index). Each store reads it its own way, so a query uses the
    /// index when its own conditions name the same columns and values (SQLite asks that they
    /// appear in the query as they do in `only`). The index's name holds a hash of `only`:
    /// changing it makes another index, for a step to add.
    pub fn index_where(self, columns: &[&str], only: &Filter) -> Self {
        let only = match &only.0 {
            Node::All => None,
            node => Some(node.clone()),
        };
        if let Some(node) = &only {
            let refused = Filter(node.clone())
                .check(&self.def, None)
                .err()
                .map(|error| error.to_string())
                .or_else(|| fixed(node).err());
            if let Some(reason) = refused {
                let mut table = self;
                table.fail(format!("a partial index: {reason}"));
                return table;
            }
        }
        self.add_index(columns, only, &[])
    }

    fn add_index(mut self, columns: &[&str], only: Option<Node>, descending: &[&str]) -> Self {
        for &name in descending {
            if !columns.contains(&name) {
                self.fail(format!(
                    "an index runs {name} from high to low and does not name it"
                ));
            }
        }
        let mut names = Vec::with_capacity(columns.len());
        for &name in columns {
            let whole = self
                .def
                .position(name)
                .map(|index| self.def.columns[index].kind.whole());
            match whole {
                Some(Some(what)) => {
                    self.fail(format!("column {name} is {what} and cannot be indexed"));
                }
                Some(None) => names.push(name.to_owned()),
                None if name == REVISION => names.push(name.to_owned()),
                None => self.fail(format!("an index names column {name}, which it lacks")),
            }
        }
        let index = Index {
            columns: names,
            only,
            descending: descending.iter().map(|name| (*name).to_owned()).collect(),
        };
        if index.columns.is_empty() {
            self.fail("an index needs a column".to_owned());
        } else if !self.def.indexes.contains(&index) {
            self.def.indexes.push(index);
        }
        self
    }

    /// A text index of the text column `column`, which [`Filter::matches`] reads: words by
    /// `search`, a row whose column is empty holding none.
    ///
    /// SQLite keeps it in a contentless FTS5 table beside this one, named by a hash of the
    /// declaration (`coqui_db_text_<hash>`), its rows named by the key when that is one whole
    /// number and otherwise by a mapping table (`coqui_db_textkey_<hash>`) of the key; triggers
    /// keep both in step with every write, SQL's included (a key SQL changes moves the row).
    /// PostgreSQL keeps it as an expression index (`coqui_ix_<hash>`). A store that holds the table without it refuses the schema
    /// (`SchemaLacking`) until [`Step::add_text_index`](super::Step::add_text_index) makes it.
    /// One text index per column; refused when the table is checked (`Usage`) for a column that
    /// is not text.
    pub fn text_index(self, column: &str, search: TextSearch) -> Self {
        self.add_text_index(column, search, None)
    }

    /// A text index of only the rows `only` answers, as [`index_where`](Self::index_where)
    /// takes a filter: a row outside it matches no words. As [`text_index`](Self::text_index)
    /// otherwise.
    pub fn text_index_where(self, column: &str, search: TextSearch, only: &Filter) -> Self {
        let only = match &only.0 {
            Node::All => None,
            node => Some(node.clone()),
        };
        if let Some(node) = &only {
            let refused = Filter(node.clone())
                .check(&self.def, None)
                .err()
                .map(|error| error.to_string())
                .or_else(|| fixed(node).err());
            if let Some(reason) = refused {
                let mut table = self;
                table.fail(format!("a partial text index: {reason}"));
                return table;
            }
        }
        self.add_text_index(column, search, only)
    }

    fn add_text_index(mut self, column: &str, search: TextSearch, only: Option<Node>) -> Self {
        match self.def.position(column) {
            Some(index) if self.def.columns[index].kind == ColumnKind::Text => {
                if self.def.text_index(column).is_some() {
                    self.fail(format!("column {column} has a text index already"));
                } else {
                    self.def.declared.push(Declared::Text {
                        column: column.to_owned(),
                        search,
                        only,
                    });
                }
            }
            Some(_) => self.fail(format!(
                "a text index is of a text column, and {column} is not one"
            )),
            None => self.fail(format!(
                "a text index names column {column}, which it lacks"
            )),
        }
        self
    }

    /// An index of the box the four columns `bounds` hold, which [`Filter::within`] and
    /// [`Filter::intersects`] use: real numbers that may not be empty, one bounds index per
    /// table.
    ///
    /// SQLite keeps it in an R*Tree beside this one (`coqui_db_bounds_<hash>`), its rows named
    /// as a text index's are, kept in step by triggers; it narrows the rows, and their own
    /// columns decide. PostgreSQL keeps a GiST index of `box(point(min_x, min_y), point(max_x,
    /// max_y))`. A row whose least value exceeds its greatest is in no area.
    pub fn bounds_index(mut self, bounds: Bounds<'_>) -> Self {
        let names = [bounds.min_x, bounds.max_x, bounds.min_y, bounds.max_y];
        if self.def.bounds().is_some() {
            self.fail("a table has one bounds index".to_owned());
            return self;
        }
        for (position, name) in names.iter().enumerate() {
            if names[..position].contains(name) {
                self.fail(format!("a bounds index names column {name} twice"));
                return self;
            }
            match self.def.position(name) {
                Some(index)
                    if self.def.columns[index].kind == ColumnKind::Real
                        && !self.def.columns[index].nullable => {}
                Some(_) => {
                    self.fail(format!(
                        "a bounds index is of real columns that may not be empty, and {name} is \
                         not one"
                    ));
                    return self;
                }
                None => {
                    self.fail(format!(
                        "a bounds index names column {name}, which it lacks"
                    ));
                    return self;
                }
            }
        }
        self.def
            .declared
            .push(Declared::Bounds(names.map(str::to_owned)));
        self
    }

    /// An index of `column` for equality, which a value of any length fits: PostgreSQL's
    /// `USING hash`, and on SQLite a B-tree of the column. [`Filter::eq`] and
    /// [`Filter::in_list`] on it use it. A nested, vector or time spec column is refused
    /// (`Usage`).
    pub fn hash_index(mut self, column: &str) -> Self {
        match self.def.position(column) {
            Some(index)
                if matches!(
                    self.def.columns[index].kind,
                    ColumnKind::Nested | ColumnKind::TimeSpec
                ) =>
            {
                self.fail(format!(
                    "a hash index is of one SQL column, and {column} is not kept in one"
                ));
            }
            Some(index) if self.def.columns[index].kind == ColumnKind::Vector => {
                self.fail(format!(
                    "a hash index is for equality, and {column} is a vector, never compared"
                ));
            }
            Some(_) => {
                let declared = Declared::Hash(column.to_owned());
                if !self.def.declared.contains(&declared) {
                    self.def.declared.push(declared);
                }
            }
            None => self.fail(format!(
                "a hash index names column {column}, which it lacks"
            )),
        }
        self
    }

    /// The table's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.def.name
    }

    /// Every column, key columns the caller named first, then the record's fields; the
    /// [`REVISION`] column this crate keeps is not among them.
    #[must_use]
    pub fn columns(&self) -> &[Column] {
        &self.def.columns
    }

    /// The key's columns, in order.
    pub fn key_columns(&self) -> impl Iterator<Item = &Column> {
        self.def.key.iter().map(|index| &self.def.columns[*index])
    }

    /// The table as declared, or `Usage` for what was refused while declaring it.
    pub(crate) fn checked(&self) -> Result<&Def> {
        if let Some(reason) = &self.error {
            return Err(Error::usage(reason.clone()));
        }
        if self.def.key.is_empty() {
            return Err(Error::usage(format!(
                "table {} has no key: name its fields with key or add a key_column",
                self.def.name
            )));
        }
        if self.def.assigned().is_some() && self.def.key.len() != 1 {
            return Err(Error::usage(format!(
                "table {}: an assigned key is the whole key",
                self.def.name
            )));
        }
        if let Err(reason) = check_nanosecond_columns(&self.def) {
            return Err(Error::usage(format!("table {}: {reason}", self.def.name)));
        }
        for unique in &self.def.uniques {
            if let Err(reason) = check_unique(&self.def, unique) {
                return Err(Error::usage(format!(
                    "table {}: unique constraint {}: {reason}",
                    self.def.name, unique.name
                )));
            }
        }
        Ok(&self.def)
    }
}

/// What the name of a `TimeSpec` column's nanoseconds ends with, after the column's own name.
pub(crate) const NANOSECONDS: &str = "_nsec";

/// The name of the column that keeps the nanoseconds of the `TimeSpec` column `name`.
pub(crate) fn nanoseconds_column(name: &str) -> String {
    format!("{name}{NANOSECONDS}")
}

/// The SQL columns that keep `column`: its own name, and for a `TimeSpec` the nanoseconds
/// beside it, in that order.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn sql_columns(column: &Column) -> Vec<String> {
    match column.kind {
        ColumnKind::TimeSpec => vec![column.name.clone(), nanoseconds_column(&column.name)],
        _ => vec![column.name.clone()],
    }
}

/// How many SQL columns keep `column`.
pub(crate) fn sql_width(column: &Column) -> usize {
    match column.kind {
        ColumnKind::TimeSpec => 2,
        _ => 1,
    }
}

/// Whether `kind` holds an instant.
pub(crate) fn is_instant(kind: ColumnKind) -> bool {
    matches!(kind, ColumnKind::TimeSpec | ColumnKind::Timestamp)
}

/// Refuses an instant column whose nanoseconds column could not be made: a name another column
/// has, letter case aside, or one longer than a name may be. A `Timestamp` keeps the name free
/// too, so a copy can turn it into a `TimeSpec`.
fn check_nanosecond_columns(def: &Def) -> core::result::Result<(), String> {
    for column in def.columns.iter().filter(|c| is_instant(c.kind)) {
        let made = nanoseconds_column(&column.name);
        check_name("an instant's nanoseconds column", &made).map_err(|reason| {
            format!(
                "instant column {} keeps its nanoseconds in column {made}: {reason}",
                column.name
            )
        })?;
        if let Some(other) = def
            .columns
            .iter()
            .find(|other| other.name.eq_ignore_ascii_case(&made))
        {
            return Err(format!(
                "instant column {} keeps its nanoseconds in column {made}, and column {} is \
                 named so too",
                column.name, other.name
            ));
        }
    }
    Ok(())
}

/// Refuses a unique constraint outside the forms a table takes.
fn check_unique(def: &Def, unique: &Unique) -> core::result::Result<(), String> {
    if unique.columns.is_empty() {
        return Err("it names no column".to_owned());
    }
    let mut positions = Vec::with_capacity(unique.columns.len());
    for name in &unique.columns {
        if name == REVISION {
            if unique.columns.iter().filter(|other| *other == name).count() > 1 {
                return Err(format!("column {name} is named twice"));
            }
            continue;
        }
        let Some(index) = def.position(name) else {
            return Err(format!("the table has no column {name}"));
        };
        if positions.contains(&index) {
            return Err(format!("column {name} is named twice"));
        }
        let column = &def.columns[index];
        if let Some(what) = column.kind.whole() {
            return Err(format!(
                "column {name} is {what}, and has no order to compare"
            ));
        }
        if column.nullable && unique.columns.len() > 1 {
            return Err(format!(
                "column {name} may be empty, and a constraint of several columns takes only \
                 columns that may not"
            ));
        }
        positions.push(index);
    }
    if def.key.iter().all(|index| positions.contains(index)) {
        return Err("its columns hold the whole key, which is unique already".to_owned());
    }
    Ok(())
}

/// Refuses a name no store can keep as it is: empty, longer than 63 bytes, or holding a
/// control character.
pub(crate) fn check_name(what: &str, name: &str) -> core::result::Result<(), String> {
    if name.is_empty() || name.len() > LONGEST_NAME || name.chars().any(char::is_control) {
        return Err(format!(
            "{what}'s name is 1 to {LONGEST_NAME} bytes with no control character"
        ));
    }
    Ok(())
}

/// Refuses what a partial index cannot hold: a query, and a value SQL cannot write.
fn fixed(node: &Node) -> core::result::Result<(), String> {
    let writable = |value: &Value| match value {
        Value::Real(number) if !number.is_finite() => {
            Err(format!("{number} is not a number SQL can write"))
        }
        Value::Text(text) if text.contains('\0') => {
            Err("a text holding NUL cannot be written into an index".to_owned())
        }
        _ => Ok(()),
    };
    match node {
        Node::InSelect(..) => Err("an in_select filter is refused".to_owned()),
        Node::InQuery(..) => Err("an in_query filter is refused".to_owned()),
        Node::Past(_) => Err("a cursor is refused".to_owned()),
        Node::Not(inner) => fixed(inner),
        Node::Compare(_, _, value) => writable(value),
        Node::In(_, values) => values.iter().try_for_each(writable),
        Node::Prefix(_, text) | Node::Contains(_, text) | Node::Suffix(_, text) => {
            writable(&Value::from(text.as_str()))
        }
        Node::And(left, right) | Node::Or(left, right) => {
            fixed(left)?;
            fixed(right)
        }
        Node::Expr(..) => Err("an expression is refused".to_owned()),
        Node::Matches(..) => Err("a text match is refused".to_owned()),
        Node::Area(..) => Err("an area is refused".to_owned()),
        Node::All | Node::IsNull(_) | Node::NotNull(_) => Ok(()),
    }
}

pub(crate) fn check_column(name: &str) -> core::result::Result<(), String> {
    check_name("a column", name)?;
    if name.to_ascii_lowercase().starts_with(RESERVED) {
        return Err(format!(
            "a column's name may not start with {RESERVED}, which this crate keeps for itself"
        ));
    }
    Ok(())
}
