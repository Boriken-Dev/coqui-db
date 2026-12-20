// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The SQL text a filter puts inside a clause (`IN (…)`): a plain subset the store's lexer reads
//! one way only, so the text can never end the clause it sits in.
//!
//! Each store's lexer has corners where text that looks closed is not (PostgreSQL ends `--` at a
//! carriage return and takes non-ASCII dollar-quote tags; SQLite reads `:a(…)` as one variable
//! token). Rather than follow every corner, anything outside the subset is refused.

use core::ops::Range;

use crate::dialect::Dialect;

/// A `$n` parameter of a clause's text: where it is, and the number it names (`u64::MAX` for one
/// too large).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Parameter {
    pub(crate) at: Range<usize>,
    pub(crate) number: u64,
}

/// Whether `byte` may be part of a name, as either store reads one.
fn in_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// The `$n` parameters of `sql`, a query put inside a clause of `dialect`'s SQL, or why the text
/// is outside the subset a clause takes.
///
/// Both stores: ASCII, with no control character but a tab and a line break; `'…'` strings and
/// `"…"` names whose only escape is a doubled quote, none after a name character or `&` (`E''`,
/// `U&''`, `X''`); no comments, no backslash, no `` ` ``; a `$` only as a `$n` parameter, after no
/// name character and before none; no `;`; parentheses that balance. SQLite: no `?`, `:`, `@`,
/// `#` or `[ ]`. PostgreSQL: `:` only in `::`, `@` only in `@@`, `@>` and `<@`, no `?` or `#`.
pub(crate) fn parameters(sql: &str, dialect: Dialect) -> Result<Vec<Parameter>, &'static str> {
    let postgres = dialect == Dialect::Postgres;
    let bytes = sql.as_bytes();
    let plain = |byte: u8| -> Result<(), &'static str> {
        if !byte.is_ascii() {
            return Err("it holds a character outside ASCII");
        }
        if (byte < b' ' && byte != b'\t' && byte != b'\n') || byte == 0x7f {
            return Err("it holds a control character other than a tab or a line break");
        }
        if byte == b'\\' {
            return Err("it holds a backslash, which some strings read as an escape");
        }
        Ok(())
    };
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        plain(byte)?;
        let before = index.checked_sub(1).map(|at| bytes[at]);
        let next = bytes.get(index + 1).copied();
        match byte {
            b'\'' | b'"' => {
                if before.is_some_and(|before| in_name(before) || before == b'&') {
                    return Err(
                        "a string or quoted name follows a name or &: E'', U&'' and the \
                                like are refused",
                    );
                }
                index += 1;
                loop {
                    let Some(&inside) = bytes.get(index) else {
                        return Err("it ends inside a string or a quoted name");
                    };
                    plain(inside)?;
                    index += 1;
                    if inside == byte {
                        if bytes.get(index) != Some(&byte) {
                            break;
                        }
                        index += 1;
                    }
                }
                continue;
            }
            b'-' if next == Some(b'-') => return Err("it holds a comment, --"),
            b'/' if next == Some(b'*') => return Err("it holds a comment, /*"),
            b'`' => return Err("it holds a `"),
            b'[' | b']' if !postgres => {
                return Err("it holds [ or ], which SQLite reads as quotes");
            }
            b'$' => {
                let digits = bytes[index + 1..]
                    .iter()
                    .take_while(|digit| digit.is_ascii_digit())
                    .count();
                let end = index + 1 + digits;
                if digits == 0
                    || before.is_some_and(in_name)
                    || bytes.get(end).copied().is_some_and(in_name)
                {
                    return Err("it holds a $ that is not a $n parameter between other words");
                }
                found.push(Parameter {
                    at: index..end,
                    number: sql[index + 1..end].parse().unwrap_or(u64::MAX),
                });
                index = end;
                continue;
            }
            b':' if postgres && next == Some(b':') => {
                index += 2;
                continue;
            }
            b'@' if postgres && matches!(next, Some(b'@' | b'>')) => {
                index += 2;
                continue;
            }
            b'<' if postgres && next == Some(b'@') => {
                index += 2;
                continue;
            }
            b'?' | b':' | b'@' | b'#' if postgres => {
                return Err("it holds ?, #, a : outside :: or an @ outside @@, @> and <@");
            }
            b'?' | b':' | b'@' | b'#' => {
                return Err("it holds ?, :, @ or #, which SQLite reads as a parameter");
            }
            b'(' => depth += 1,
            b')' if depth == 0 => {
                return Err("its parentheses do not balance: it closes one it never opened");
            }
            b')' => depth -= 1,
            b';' => return Err("it holds a ;, and it is one query"),
            _ => {}
        }
        index += 1;
    }
    if depth > 0 {
        return Err("its parentheses do not balance: it leaves one open");
    }
    Ok(found)
}

/// `sql` with each of its `parameters` numbered `by` more.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn shifted(sql: &str, parameters: &[Parameter], by: u64) -> String {
    let mut out = String::with_capacity(sql.len() + parameters.len());
    let mut from = 0;
    for parameter in parameters {
        out.push_str(&sql[from..parameter.at.start]);
        out.push('$');
        out.push_str(&parameter.number.saturating_add(by).to_string());
        from = parameter.at.end;
    }
    out.push_str(&sql[from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(sql: &str, dialect: Dialect) -> Result<Vec<u64>, &'static str> {
        parameters(sql, dialect).map(|found| found.iter().map(|p| p.number).collect())
    }

    #[test]
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    fn parameters_are_numbered_outside_strings_and_names() {
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            let sql = "SELECT k FROM t WHERE a = $1 AND b = '$2' AND \"$3\" = $2 AND c = 'it''s'";
            let found = parameters(sql, dialect).unwrap();
            assert_eq!(
                shifted(sql, &found, 10),
                "SELECT k FROM t WHERE a = $11 AND b = '$2' AND \"$3\" = $12 AND c = 'it''s'"
            );
            assert_eq!(
                numbers("$99999999999999999999", dialect),
                Ok(vec![u64::MAX])
            );
        }
    }

    #[test]
    fn text_outside_the_subset_is_refused_on_both() {
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            for sql in [
                "1 = 0 --\r) OR (1 = 1 --\n",
                "1 = 0 /* ) */",
                "k = $é$($é$) OR (1 = 1 OR k = $é$)$é$",
                "k = $$)$$",
                "k = $a$)$a$",
                "CASE WHEN 1 = 1 THEN$1 END",
                "k = $1a",
                "k = E'\\' ) OR (1 = 1'",
                "k = U&'x'",
                "k = 'a\\'",
                "k = 'é'",
                "k = `a`",
                "k = ?1",
                "k = #a",
                "k = :a($1')) OR ((1 = 1 --'\n)",
                "k = @a($1')) OR ((1 = 1 --'\n)",
                "k = :n::a($1')) OR ((1 = 1 --'\n)",
                "1) OR (1",
                "(1",
                "1; DROP TABLE t",
                "k = 'open",
                "k = \"open",
                "k = 1\r",
            ] {
                assert!(parameters(sql, dialect).is_err(), "{dialect}: {sql}");
            }
        }
    }

    #[test]
    fn each_store_takes_its_own_operators() {
        let search =
            "SELECT k FROM t WHERE to_tsvector('simple', w) @@ plainto_tsquery('simple', $1)";
        assert_eq!(numbers(search, Dialect::Postgres), Ok(vec![1]));
        assert!(numbers(search, Dialect::Sqlite).is_err());
        for sql in [
            "SELECT k::text FROM t WHERE n::bigint > $1::bigint",
            "SELECT k FROM t WHERE ARRAY[n] <@ ARRAY[1, 3] OR tags @> ARRAY['a']",
        ] {
            assert!(numbers(sql, Dialect::Postgres).is_ok(), "{sql}");
            assert!(numbers(sql, Dialect::Sqlite).is_err(), "{sql}");
        }
        for sql in [
            "k = n::a($1')) OR ((1 = 1 --'\n)",
            "k = @@a",
            "k = :a",
            "k = ?",
        ] {
            assert!(numbers(sql, Dialect::Sqlite).is_err(), "{sql}");
        }
        for sql in ["k = :a", "k = @a", "k = ?", "k ? 'a'", "k = #a"] {
            assert!(numbers(sql, Dialect::Postgres).is_err(), "{sql}");
        }
        let compound = "SELECT k FROM t WHERE n > $1 UNION SELECT 'a' EXCEPT SELECT \"k\" FROM t";
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            assert_eq!(numbers(compound, dialect), Ok(vec![1]));
        }
    }
}
