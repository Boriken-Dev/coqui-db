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

#[cfg(any(feature = "sqlite", feature = "postgres"))]
/// What the text of a statement is made of, read without parsing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shape {
    /// The first word, in upper case; empty when the text has none.
    pub(crate) keyword: String,
    /// How many statements the text holds: runs of code between `;`.
    pub(crate) statements: usize,
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
/// The first word and the number of statements of `sql`, leaving strings, quoted names and
/// comments out of both.
pub(crate) fn shape(sql: &str, brackets: Brackets) -> Shape {
    let mut keyword = String::new();
    let mut statements = 0;
    let mut open = false;
    let mut index = 0;
    while index < sql.len() {
        match skip(sql, index, brackets) {
            Some(Skipped::Comment(end)) => index = end,
            Some(Skipped::Quoted(end)) => {
                open = true;
                index = end;
            }
            None => {
                let character = sql[index..].chars().next().expect("inside the text");
                if character == ';' {
                    statements += usize::from(open);
                    open = false;
                } else if !character.is_whitespace() {
                    if !open && statements == 0 && keyword.is_empty() {
                        keyword = sql[index..]
                            .chars()
                            .take_while(char::is_ascii_alphabetic)
                            .collect::<String>()
                            .to_ascii_uppercase();
                    }
                    open = true;
                }
                index += character.len_utf8();
            }
        }
    }
    statements += usize::from(open);
    Shape {
        keyword,
        statements,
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    fn the_first_word_and_the_statements_leave_out_text_and_comments() {
        let one = shape(
            "  /* c */ select ';' , \"a;b\" -- x;\n FROM t ;  -- end",
            Brackets::Plain,
        );
        assert_eq!((one.keyword.as_str(), one.statements), ("SELECT", 1));
        let two = shape("SELECT 1; SELECT 2", Brackets::Plain);
        assert_eq!(two.statements, 2);
        let none = shape(" ; -- nothing ", Brackets::Plain);
        assert_eq!((none.keyword.as_str(), none.statements), ("", 0));
        let body = shape("SELECT $$a;b$$, $1", Brackets::Plain);
        assert_eq!(body.statements, 1);
        let bracket = shape("SELECT [a;b] FROM t", Brackets::Quote);
        assert_eq!(bracket.statements, 1);
    }
}
