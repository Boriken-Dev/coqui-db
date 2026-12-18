// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reading schema text: its statements, what each makes, and the columns of each table.

use crate::error::{Error, Result};
use crate::lex::{Brackets, Skipped, skip};

/// What a statement of a schema makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Made {
    /// A table, a virtual table included.
    Table,
    /// An index.
    Index,
    /// A view.
    View,
}

/// One repeatable statement of a schema's objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Statement {
    pub(crate) made: Made,
    /// The name of what it makes, in lower case.
    pub(crate) creates: String,
    /// For a table, its columns in lower case.
    pub(crate) columns: Option<Vec<String>>,
    pub(crate) text: String,
}

/// The statements of `text`, in order, with comments removed. A `;` inside a string, a quoted
/// name or a comment does not end one.
pub(crate) fn split(text: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < text.len() {
        match skip(text, index, Brackets::Plain) {
            Some(Skipped::Quoted(end)) => {
                current.push_str(&text[index..end]);
                index = end;
            }
            Some(Skipped::Comment(end)) => {
                current.push(' ');
                index = end;
            }
            None => {
                let character = text[index..].chars().next().expect("inside the text");
                if character == ';' {
                    push_trimmed(&mut statements, &current);
                    current.clear();
                } else {
                    current.push(character);
                }
                index += character.len_utf8();
            }
        }
    }
    push_trimmed(&mut statements, &current);
    statements
}

fn push_trimmed(statements: &mut Vec<String>, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        statements.push(text.to_owned());
    }
}

/// The objects `text` makes.
///
/// # Errors
///
/// `InvalidData` for any statement that could not be run again at every open: all but `CREATE
/// TABLE`, `CREATE VIRTUAL TABLE`, `CREATE INDEX`, `CREATE UNIQUE INDEX` and `CREATE VIEW`, each
/// with `IF NOT EXISTS`, and `CREATE OR REPLACE VIEW`.
pub(crate) fn objects(text: &str) -> Result<Vec<Statement>> {
    split(text)
        .into_iter()
        .map(|statement| {
            let (made, creates) = classify(&statement).ok_or_else(|| {
                Error::invalid_data(format!("not a repeatable statement: {statement}"))
            })?;
            let columns = match made {
                Made::Table => Some(made_columns(&statement)?),
                _ => None,
            };
            Ok(Statement {
                made,
                creates,
                columns,
                text: statement,
            })
        })
        .collect()
}

/// The `INSERT` statements of `text`.
///
/// # Errors
///
/// `InvalidData` for any other statement.
pub(crate) fn inserts(text: &str) -> Result<Vec<String>> {
    split(text)
        .into_iter()
        .map(|statement| {
            if words(&statement, 2) == ["INSERT", "INTO"] {
                Ok(statement)
            } else {
                Err(Error::invalid_data(format!(
                    "a seed is made of INSERT statements: {statement}"
                )))
            }
        })
        .collect()
}

/// The first `count` words of `statement`, in upper case.
fn words(statement: &str, count: usize) -> Vec<String> {
    statement
        .split_whitespace()
        .take(count)
        .map(|word| word.split('(').next().unwrap_or(word).to_ascii_uppercase())
        .collect()
}

fn classify(statement: &str) -> Option<(Made, String)> {
    let head = words(statement, 8);
    let head: Vec<&str> = head.iter().map(String::as_str).collect();
    let (made, skip) = match head.as_slice() {
        ["CREATE", "TABLE", "IF", "NOT", "EXISTS", ..] => (Made::Table, 5),
        ["CREATE", "VIRTUAL", "TABLE", "IF", "NOT", "EXISTS", ..] => (Made::Table, 6),
        ["CREATE", "INDEX", "IF", "NOT", "EXISTS", ..] => (Made::Index, 5),
        ["CREATE", "UNIQUE", "INDEX", "IF", "NOT", "EXISTS", ..] => (Made::Index, 6),
        ["CREATE", "VIEW", "IF", "NOT", "EXISTS", ..] => (Made::View, 5),
        ["CREATE", "OR", "REPLACE", "VIEW", ..] => (Made::View, 4),
        _ => return None,
    };
    let name = statement.split_whitespace().nth(skip)?;
    let name = name.split('(').next().unwrap_or(name);
    let name = name.trim_matches(|character| matches!(character, '"' | '`' | '[' | ']'));
    (!name.is_empty()).then(|| (made, name.to_ascii_lowercase()))
}

/// The columns a `CREATE TABLE` names, in lower case: each element of its column list but table
/// constraints and, of a virtual table, `key=value` options.
fn made_columns(text: &str) -> Result<Vec<String>> {
    let unreadable = || Error::invalid_data(format!("no column list in: {text}"));
    let open = text.find('(').ok_or_else(unreadable)?;
    let mut elements = Vec::new();
    let (mut depth, mut from, mut closed) = (0usize, open + 1, false);
    let mut index = open + 1;
    while index < text.len() {
        if let Some(Skipped::Quoted(end) | Skipped::Comment(end)) =
            skip(text, index, Brackets::Plain)
        {
            index = end;
            continue;
        }
        let character = text[index..].chars().next().expect("inside the text");
        match character {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => {
                elements.push(&text[from..index]);
                closed = true;
                break;
            }
            ',' if depth == 0 => {
                elements.push(&text[from..index]);
                from = index + 1;
            }
            _ => {}
        }
        index += character.len_utf8();
    }
    if !closed {
        return Err(unreadable());
    }
    let mut columns = Vec::new();
    for element in elements {
        let (first, rest, quoted) = first_word(element).ok_or_else(unreadable)?;
        let constraint = [
            "PRIMARY",
            "UNIQUE",
            "FOREIGN",
            "CHECK",
            "CONSTRAINT",
            "EXCLUDE",
        ]
        .iter()
        .any(|word| !quoted && first.eq_ignore_ascii_case(word));
        // `key=value` and `key = value` are options of a virtual table, not columns.
        if !constraint && !rest.starts_with('=') {
            columns.push(first.to_ascii_lowercase());
        }
    }
    Ok(columns)
}

/// The name an element of a column list starts with, quotes taken off, and what follows it with
/// its leading whitespace removed, and whether it was quoted. A quoted name may hold spaces; an
/// unquoted one ends at whitespace, `=` or `(`.
fn first_word(element: &str) -> Option<(&str, &str, bool)> {
    let element = element.trim_start();
    let close = match element.chars().next()? {
        '"' => Some('"'),
        '`' => Some('`'),
        '[' => Some(']'),
        _ => None,
    };
    if let Some(close) = close {
        let inner = &element[1..];
        if let Some(end) = inner.find(close) {
            return Some((&inner[..end], inner[end + 1..].trim_start(), true));
        }
    }
    let end = element
        .find(|character: char| character.is_whitespace() || matches!(character, '=' | '('))
        .unwrap_or(element.len());
    Some((&element[..end], element[end..].trim_start(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_skip_constraints_options_and_commas_inside_expressions() {
        let columns = made_columns(
            "CREATE TABLE IF NOT EXISTS t (a INTEGER, \"B\" TEXT DEFAULT 'x,y', \
             c tsvector GENERATED ALWAYS AS (to_tsvector('simple'::regconfig, a)) STORED, \
             PRIMARY KEY (a, c), UNIQUE (a))",
        )
        .unwrap();
        assert_eq!(columns, ["a", "b", "c"]);
        let virtual_columns = made_columns(
            "CREATE VIRTUAL TABLE IF NOT EXISTS v USING fts5(body, tokenize='porter')",
        )
        .unwrap();
        assert_eq!(virtual_columns, ["body"]);
    }

    #[test]
    fn an_fts5_column_with_a_flag_and_spaced_options_are_read_as_columns_and_options() {
        let columns = made_columns(
            "CREATE VIRTUAL TABLE IF NOT EXISTS v USING fts5(title, item UNINDEXED, \"note\" UNINDEXED, \
             tokenize = 'porter unicode61', prefix='2 3', content = '')",
        )
        .unwrap();
        assert_eq!(columns, ["title", "item", "note"]);
    }

    #[test]
    fn a_quoted_name_may_hold_spaces_and_a_constraint_may_have_no_space_before_its_list() {
        let columns = made_columns(
            "CREATE TABLE IF NOT EXISTS t (\"my col\" INTEGER, [other one] TEXT, \"check\" INTEGER, \
             CHECK(a > 0), UNIQUE(a), PRIMARY KEY(a))",
        )
        .unwrap();
        assert_eq!(columns, ["my col", "other one", "check"]);
    }

    #[test]
    fn a_name_is_read_whatever_follows_it() {
        for (statement, name) in [
            ("CREATE TABLE IF NOT EXISTS Foo(a INTEGER)", "foo"),
            ("create table if not exists \"Bar\" (a INTEGER)", "bar"),
            ("CREATE UNIQUE INDEX IF NOT EXISTS idx ON t (a)", "idx"),
            ("CREATE OR REPLACE VIEW v AS SELECT 1", "v"),
        ] {
            assert_eq!(classify(statement).unwrap().1, name, "{statement}");
        }
    }
}
