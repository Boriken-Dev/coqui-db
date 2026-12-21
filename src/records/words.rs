// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Words: the one rule that splits text into words, and the words a text match looks for.

use crate::error::{Error, Result};

/// The longest word, in bytes as written: PostgreSQL leaves a longer one out of a `tsvector`.
const LONGEST_WORD: usize = 2047;

/// How a match takes its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Any,
    All,
    Phrase,
}

/// The words a [`Filter::matches`](super::Filter::matches) looks for in a text index's column.
///
/// The word rule, the same on every store and what [`split`](Self::split) applies: a word is a
/// maximal run of characters for which `char::is_alphanumeric` holds, of at most 2047 bytes as
/// written, lower-cased by `str::to_lowercase`. A longer run is no word: PostgreSQL leaves it
/// out of a text index, and a match leaves it out of what it looks for. Nothing is stemmed or
/// folded but case. The limit holds where the column is written by `split`: a longer word
/// written another way (by SQL, or by a writer of its own) is kept in the column and no match
/// ever finds it.
///
/// Lower-casing can add a mark that is no letter (`İ` is `i` and U+0307), so a stored word
/// split again is another question: split the asker's text, never stored words.
///
/// The words reach the store as parameters, never as query syntax: a quote, a star or a keyword
/// in a term is only a character.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Words {
    pub(crate) mode: Mode,
    /// Empty when every word the text held was too long: no row has it.
    pub(crate) terms: Vec<String>,
}

impl Words {
    /// The rows holding at least one of the words of `terms`, each split by the rule.
    ///
    /// # Errors
    ///
    /// `Usage` when `terms` hold no word at all. When every word is longer than a word may be,
    /// the match answers no row.
    pub fn any<S: AsRef<str>>(terms: impl IntoIterator<Item = S>) -> Result<Words> {
        let mut found = false;
        let mut words: Vec<String> = Vec::new();
        for term in terms {
            for run in runs(term.as_ref()) {
                found = true;
                if let Some(word) = word(run)
                    && !words.contains(&word)
                {
                    words.push(word);
                }
            }
        }
        Self::made(Mode::Any, found, words)
    }

    /// The rows holding every word of `text`; a word longer than a word may be is left out.
    ///
    /// # Errors
    ///
    /// `Usage` when `text` holds no word. When every word is too long, the match answers no
    /// row.
    pub fn all(text: &str) -> Result<Words> {
        let mut found = false;
        let mut words: Vec<String> = Vec::new();
        for run in runs(text) {
            found = true;
            if let Some(word) = word(run)
                && !words.contains(&word)
            {
                words.push(word);
            }
        }
        Self::made(Mode::All, found, words)
    }

    /// The rows holding the words of `text` next to one another, in order. A phrase holding a
    /// word longer than a word may be answers no row, as no store keeps such a word in place.
    ///
    /// # Errors
    ///
    /// `Usage` when `text` holds no word.
    pub fn phrase(text: &str) -> Result<Words> {
        let mut found = false;
        let mut words = Vec::new();
        let mut whole = true;
        for run in runs(text) {
            found = true;
            match word(run) {
                Some(word) => words.push(word),
                None => whole = false,
            }
        }
        if !whole {
            words.clear();
        }
        Self::made(Mode::Phrase, found, words)
    }

    fn made(mode: Mode, found: bool, terms: Vec<String>) -> Result<Words> {
        if !found {
            return Err(Error::usage(
                "a text match looks for at least one word: the text holds none",
            ));
        }
        Ok(Words { mode, terms })
    }

    /// The words of `text` by the rule, in order and repeats kept: what a column a
    /// [`TextSearch::Words`](super::TextSearch::Words) index reads holds, joined by one space.
    pub fn split(text: &str) -> impl Iterator<Item = String> + '_ {
        runs(text).filter_map(word)
    }

    /// The FTS5 query string: each word in double quotes, a quote in it doubled, joined by `OR`
    /// for any, by a space for all, and inside one pair of quotes for a phrase.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn fts5_query(&self) -> String {
        let quoted = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
        match self.mode {
            Mode::Any => self
                .terms
                .iter()
                .map(|term| quoted(term))
                .collect::<Vec<_>>()
                .join(" OR "),
            Mode::All => self
                .terms
                .iter()
                .map(|term| quoted(term))
                .collect::<Vec<_>>()
                .join(" "),
            Mode::Phrase => quoted(&self.terms.join(" ")),
        }
    }
}

/// The maximal runs of alphanumeric characters in `text`.
fn runs(text: &str) -> impl Iterator<Item = &str> + '_ {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|run| !run.is_empty())
}

/// `run` as a word, or none when it is longer than a word may be.
fn word(run: &str) -> Option<String> {
    (run.len() <= LONGEST_WORD).then(|| run.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_splits_on_anything_but_letters_and_digits_and_lowers_case() {
        let words: Vec<String> = Words::split("Café-BAR, 3.14 ÑANDÚ ẞig x² 東京タワー").collect();
        assert_eq!(
            words,
            ["café", "bar", "3", "14", "ñandú", "ßig", "x²", "東京タワー"]
        );
        let long = "a".repeat(2048);
        let kept = "b".repeat(2047);
        let words: Vec<String> = Words::split(&format!("{long} {kept} c")).collect();
        assert_eq!(words, [kept.clone(), "c".to_owned()]);
    }

    #[test]
    fn a_question_of_no_word_is_usage_and_one_of_long_words_matches_nothing() {
        assert!(Words::any(Vec::<String>::new()).is_err());
        assert!(Words::any(["", " - "]).is_err());
        assert!(Words::all("...").is_err());
        assert!(Words::phrase("").is_err());
        let long = "a".repeat(2048);
        assert!(Words::any([long.as_str()]).unwrap().terms.is_empty());
        assert_eq!(
            Words::all(&format!("{long} short")).unwrap().terms,
            ["short"]
        );
        assert!(
            Words::phrase(&format!("x {long} y"))
                .unwrap()
                .terms
                .is_empty()
        );
    }

    #[test]
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    fn fts5_strings_quote_every_term_and_double_a_quote() {
        assert_eq!(
            Words::any(["Or", "and", "or"]).unwrap().fts5_query(),
            "\"or\" OR \"and\""
        );
        assert_eq!(
            Words::all("near NOT").unwrap().fts5_query(),
            "\"near\" \"not\""
        );
        assert_eq!(
            Words::phrase("say \"hi\" there").unwrap().fts5_query(),
            "\"say hi there\""
        );
        // A term the rule never makes still cannot reach FTS5's syntax.
        let crafted = Words {
            mode: Mode::Any,
            terms: vec!["a\"b".to_owned(), "c*".to_owned(), "-d:e".to_owned()],
        };
        assert_eq!(crafted.fts5_query(), "\"a\"\"b\" OR \"c*\" OR \"-d:e\"");
    }
}
