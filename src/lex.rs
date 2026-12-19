// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Finding the parts of SQL text that are not code: strings, quoted names and comments.

/// What a part that is not code is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// A string, a quoted name or a dollar-quoted body.
    Quoted(usize),
    /// A `--` or `/* */` comment.
    Comment(usize),
}

/// Whether `[name]` quotes a name, as SQLite reads it; PostgreSQL's `[` subscripts an array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Brackets {
    Quote,
    Plain,
}

/// If a string, a quoted name, a dollar-quoted body or a comment starts at byte `at` of `sql`,
/// where it ends (the byte after it). An unterminated one runs to the end of the text.
pub(crate) fn skip(sql: &str, at: usize, brackets: Brackets) -> Option<Skipped> {
    if at >= sql.len() || !sql.is_char_boundary(at) {
        return None;
    }
    let bytes = sql.as_bytes();
    let rest = &sql[at..];
    match bytes[at] {
        b'\'' => Some(Skipped::Quoted(closing(bytes, at, b'\''))),
        b'"' => Some(Skipped::Quoted(closing(bytes, at, b'"'))),
        b'`' => Some(Skipped::Quoted(closing(bytes, at, b'`'))),
        b'[' if brackets == Brackets::Quote => Some(Skipped::Quoted(
            rest.find(']').map_or(sql.len(), |end| at + end + 1),
        )),
        b'-' if rest.starts_with("--") => Some(Skipped::Comment(
            rest.find('\n').map_or(sql.len(), |end| at + end),
        )),
        b'/' if rest.starts_with("/*") => Some(Skipped::Comment(
            rest[2..]
                .find("*/")
                .map_or(sql.len(), |end| at + 2 + end + 2),
        )),
        b'$' => dollar_quoted(sql, at).map(Skipped::Quoted),
        _ => None,
    }
}

/// The byte after the quote that closes the one at `at`, a doubled quote being a literal one.
fn closing(bytes: &[u8], at: usize, quote: u8) -> usize {
    let mut index = at + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

/// The end of a PostgreSQL `$tag$ … $tag$` body that starts at `at`. A `$` followed by digits is
/// a parameter, not a tag.
fn dollar_quoted(sql: &str, at: usize) -> Option<usize> {
    let rest = &sql[at + 1..];
    let tag_length =
        rest.find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))?;
    if !rest[tag_length..].starts_with('$') {
        return None;
    }
    let tag = &rest[..tag_length];
    if tag.starts_with(|character: char| character.is_ascii_digit()) {
        return None;
    }
    let opening = format!("${tag}$");
    let body = at + opening.len();
    Some(
        sql[body..]
            .find(&opening)
            .map_or(sql.len(), |end| body + end + opening.len()),
    )
}

/// `sql` with each `$n` parameter written `$(n + by)`, and the numbers it names, in order.
///
/// A `$` inside a string, a quoted name or a comment is text, as is one inside a dollar-quoted
/// body on PostgreSQL (`Brackets::Plain`); SQLite (`Brackets::Quote`) has no dollar quotes. A
/// number too large for `u64` is named as `u64::MAX`.
#[cfg(feature = "records")]
pub(crate) fn shift_parameters(sql: &str, brackets: Brackets, by: u64) -> (String, Vec<u64>) {
    let mut out = String::with_capacity(sql.len());
    let mut named = Vec::new();
    let bytes = sql.as_bytes();
    let mut index = 0;
    while index < sql.len() {
        let dollar = bytes[index] == b'$';
        if let Some(Skipped::Quoted(end) | Skipped::Comment(end)) = skip(sql, index, brackets)
            && (!dollar || brackets == Brackets::Plain)
        {
            out.push_str(&sql[index..end]);
            index = end;
        } else if dollar && bytes.get(index + 1).is_some_and(u8::is_ascii_digit) {
            let digits = sql[index + 1..]
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(sql.len() - index - 1);
            let number = sql[index + 1..index + 1 + digits]
                .parse::<u64>()
                .unwrap_or(u64::MAX);
            named.push(number);
            out.push('$');
            out.push_str(&number.saturating_add(by).to_string());
            index += 1 + digits;
        } else {
            let character = sql[index..].chars().next().expect("inside the text");
            out.push(character);
            index += character.len_utf8();
        }
    }
    (out, named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "records")]
    #[test]
    fn parameters_shift_outside_strings_names_and_comments() {
        let sql = "SELECT id FROM t WHERE a = $1 AND b = '$2' AND \"$3\" = $2 -- $4\n/* $5 */";
        let (shifted, named) = shift_parameters(sql, Brackets::Plain, 10);
        assert_eq!(
            shifted,
            "SELECT id FROM t WHERE a = $11 AND b = '$2' AND \"$3\" = $12 -- $4\n/* $5 */"
        );
        assert_eq!(named, [1, 2]);
        let (shifted, named) = shift_parameters("$q$ $1 $q$ || $1 [$2]", Brackets::Plain, 1);
        assert_eq!(
            (shifted.as_str(), named),
            ("$q$ $1 $q$ || $2 [$3]", vec![1, 2])
        );
        let (shifted, named) = shift_parameters("$q$ $1 $q$ || [$2]", Brackets::Quote, 1);
        assert_eq!((shifted.as_str(), named), ("$q$ $2 $q$ || [$2]", vec![1]));
        assert_eq!(
            shift_parameters("$99999999999999999999", Brackets::Plain, 0).1,
            [u64::MAX]
        );
    }

    fn end_of(sql: &str, brackets: Brackets) -> Option<Skipped> {
        skip(sql, 0, brackets)
    }

    #[test]
    fn a_doubled_quote_does_not_end_a_string() {
        assert_eq!(
            end_of("'it''s' x", Brackets::Plain),
            Some(Skipped::Quoted(7))
        );
    }

    #[test]
    fn a_dollar_quoted_body_runs_to_its_own_tag() {
        assert_eq!(
            end_of("$a$ x $b$ y $a$ z", Brackets::Plain),
            Some(Skipped::Quoted(15))
        );
        assert_eq!(
            end_of("$$ ; $$ z", Brackets::Plain),
            Some(Skipped::Quoted(7))
        );
    }

    #[test]
    fn a_parameter_is_not_a_dollar_quote() {
        assert_eq!(end_of("$1 + $2$", Brackets::Plain), None);
        assert_eq!(end_of("$name", Brackets::Plain), None);
    }

    #[test]
    fn brackets_quote_only_where_asked() {
        assert_eq!(end_of("[a b] c", Brackets::Quote), Some(Skipped::Quoted(5)));
        assert_eq!(end_of("[1]", Brackets::Plain), None);
    }

    #[test]
    fn comments_end_where_their_kind_ends() {
        assert_eq!(
            end_of("-- x\ny", Brackets::Plain),
            Some(Skipped::Comment(4))
        );
        assert_eq!(
            end_of("/* x */y", Brackets::Plain),
            Some(Skipped::Comment(7))
        );
        assert_eq!(
            end_of("/* open", Brackets::Plain),
            Some(Skipped::Comment(7))
        );
    }
}
