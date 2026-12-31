//! Search over buffer text (`docs/search.org`, DESIGN §14).
//!
//! Query compilation and execution are done in Rust; Lua supplies specs and
//! consumes match ranges in bulk. Execution materializes the searched range via
//! `TextStore::slice` and runs the `regex` engine over the copy: the copy
//! is bounded by the same size threshold that bounds scan time. A
//! version-keyed text cache or `regex-cursor` would avoid it, and neither is
//! worth having unless the `measure_search` harness shows so.
//!
//! All positions are absolute byte offsets into the buffer; a query executed
//! over a sub-range reports matches in buffer coordinates. Searching a
//! sub-range treats its edges as text boundaries (`\b`, `^`, `$` anchor at
//! the slice edge; `docs/search.org`).
//! A [`by_line`](SearchSpec::by_line) query is the exception: its context is
//! always whole lines, and the sub-range only says where a match may start.

use std::ops::{ControlFlow, Range};

use regex::{Regex, RegexBuilder};

use crate::edit::{ByteRange, EditOp};
use crate::error::{Error, Result};

/// Cap on enumerated matches. A clipped set still counts, navigates, and
/// highlights, but replace-all returns an error for it, because silently
/// replacing a match set known to be incomplete would mislead the user.
pub const MATCH_CAP: usize = 10_000;

/// A search query: the boundary type between Lua and the engine
/// (`docs/search.org`). Plain data; compile with [`SearchQuery::compile`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchSpec {
    pub pattern: String,
    /// When `false`, the pattern is literal text (escaped before compilation).
    pub regex: bool,
    pub case_insensitive: bool,
    /// Match only where no word character touches either end (the compiled
    /// pattern is wrapped as `\b{start-half}(?:pattern)\b{end-half}`, which is
    /// Unicode-aware). A full `\b` would never match beside punctuation: it
    /// needs a word character on one side.
    pub whole_word: bool,
    /// Keep only the first match on each line, as vim's `:s` does without the
    /// `g` flag (docs/keybinding_packages.org). A line ends where the
    /// buffer's do: at LF, CRLF or a lone CR. A match that itself spans lines
    /// counts for the line it starts on.
    pub first_per_line: bool,
    /// Treat the text as a list of lines, the way vim's `:s` and sed do,
    /// rather than as one string (`docs/search.org`). Each line's content
    /// is matched on its own, so `\s+$` cannot consume a newline and join
    /// two lines, and the empty text after a final newline is not a line. A
    /// pattern that spells a newline (`\n`) is the one that can match one:
    /// it then runs over the text from the line it starts on, `\n` matches
    /// any line ending, and a replacement never removes the newline that
    /// ends the buffer.
    pub by_line: bool,
}

/// The result of enumerating matches: absolute, non-overlapping byte ranges
/// in ascending order. `find_iter` semantics guarantee an empty match
/// advances one character, so ranges never coincide; adjacency
/// (`end == start`) is legal, and
/// [`Buffer::apply`](crate::buffer::Buffer::apply)'s overlap rule permits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matches {
    pub ranges: Vec<ByteRange>,
    /// True when enumeration stopped at the cap; the set is a prefix.
    pub clipped: bool,
}

/// How a compiled query walks the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// The text as one string.
    Whole,
    /// Each line's content separately ([`SearchSpec::by_line`]).
    Lines,
    /// The text as one string, for a by-line pattern that spells a newline.
    AcrossLines,
}

/// A compiled query. Compilation failures are user typos, not programmer
/// errors: the Lua surface reports them as `nil, err` (DESIGN §9).
#[derive(Debug)]
pub struct SearchQuery {
    regex: Regex,
    /// Whether replacement strings undergo `$1`/`${name}` capture expansion
    /// (regex specs) or insert verbatim (literal specs).
    expand_replacement: bool,
    first_per_line: bool,
    walk: Walk,
}

/// One match: `range` within `hay`, the string it was found in, which
/// starts at `hay_at` in the searched text. It keeps the haystack so that a
/// replacement can read the captures in the context the match was made in.
struct Found<'t> {
    hay: &'t str,
    hay_at: usize,
    range: Range<usize>,
}

impl Found<'_> {
    fn absolute(&self) -> Range<usize> {
        self.hay_at + self.range.start..self.hay_at + self.range.end
    }
}

/// The offset just past the line ending (LF, CRLF or a lone CR) of the line
/// `at` is on, or `None` on the last line.
fn next_line_start(text: &str, at: usize) -> Option<usize> {
    let end = at + text[at..].find(['\n', '\r'])?;
    let ending = if text[end..].starts_with("\r\n") {
        2
    } else {
        1
    };
    Some(end + ending)
}

/// `line` without its line ending, if it has one.
fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix(['\n', '\r']))
        .unwrap_or(line)
}

/// `pattern` with every newline it spells (`\n`, or the character itself)
/// outside a character class widened to match any line ending, or `None` when
/// it spells none. A newline inside a class (`[,\n]`) counts as spelled but
/// is left alone: a class matches one character.
///
/// Only a spelled newline crosses a line, so the constructs that would match
/// one incidentally are narrowed: `\s`, `\D`, `\W` and negated classes. Without
/// that `b\s*\n` would run through every empty line below its own.
fn widen_newlines(pattern: &str) -> Option<String> {
    const NEWLINE: &str = r"(?:\r\n?|\n)";
    const NOT_NEWLINE: &str = r"\r\n";
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut class_depth = 0usize;
    let mut spelled = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let escaped = chars.next();
                if escaped == Some('n') {
                    spelled = true;
                    if class_depth == 0 {
                        out.push_str(NEWLINE);
                        continue;
                    }
                }
                if let Some(class @ ('s' | 'D' | 'W')) = escaped {
                    out.push_str(&format!(r"[\{class}&&[^{NOT_NEWLINE}]]"));
                    continue;
                }
                out.push(c);
                out.extend(escaped);
            }
            '\n' => {
                spelled = true;
                if class_depth == 0 {
                    out.push_str(NEWLINE);
                } else {
                    out.push(c);
                }
            }
            '[' => {
                class_depth += 1;
                out.push(c);
                // A `]` directly after the opening (or its `^`) is literal.
                if chars.next_if_eq(&'^').is_some() {
                    out.push('^');
                    out.push_str(NOT_NEWLINE);
                }
                if chars.next_if_eq(&']').is_some() {
                    out.push_str(r"\]");
                }
            }
            ']' => {
                class_depth = class_depth.saturating_sub(1);
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    spelled.then_some(out)
}

impl SearchQuery {
    pub fn compile(spec: &SearchSpec) -> Result<SearchQuery> {
        let mut pattern = if spec.regex {
            spec.pattern.clone()
        } else {
            regex::escape(&spec.pattern)
        };
        let mut walk = Walk::Whole;
        if spec.by_line {
            walk = Walk::Lines;
            if let Some(widened) = widen_newlines(&pattern) {
                pattern = widened;
                walk = Walk::AcrossLines;
            }
        }
        if spec.whole_word {
            pattern = format!(r"\b{{start-half}}(?:{pattern})\b{{end-half}}");
        }
        // Over text that holds several lines, `^` and `$` are line anchors.
        // CRLF mode puts `$` before the `\r\n` of a buffer that keeps its
        // CRLF endings, and keeps `.` off the `\r`. A lone line's content
        // needs neither: its edges are the haystack's.
        let several_lines = walk != Walk::Lines;
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(spec.case_insensitive)
            .multi_line(several_lines)
            .crlf(several_lines)
            .build()
            .map_err(|e| Error::InvalidPattern {
                message: e.to_string(),
            })?;
        Ok(SearchQuery {
            regex,
            expand_replacement: spec.regex,
            first_per_line: spec.first_per_line,
            walk,
        })
    }

    /// The slice of a `len`-byte text this query must see to search `range`
    /// of it: the range itself or, for a by-line query, the whole lines it
    /// touches, extended to the end of the text when a match may run across
    /// lines.
    /// `line_start(at)` and `line_end(at)` bound the line holding `at`, the
    /// latter past its newline.
    pub(crate) fn context(
        &self,
        range: &ByteRange,
        len: usize,
        line_start: impl Fn(usize) -> Result<usize>,
        line_end: impl Fn(usize) -> Result<usize>,
    ) -> Result<ByteRange> {
        match self.walk {
            Walk::Whole => Ok(range.clone()),
            Walk::Lines => {
                let start = line_start(range.start)?;
                let whole_lines = range.end > start && line_start(range.end)? == range.end;
                let end = if whole_lines {
                    range.end
                } else {
                    line_end(range.end)?
                };
                Ok(start..end)
            }
            Walk::AcrossLines => Ok(line_start(range.start)?..len),
        }
    }

    /// Visit the matches starting in `within`, in ascending order and never
    /// overlapping, until `visit` breaks.
    fn scan<'t>(
        &self,
        text: &'t str,
        within: Range<usize>,
        mut visit: impl FnMut(Found<'t>) -> ControlFlow<()>,
    ) {
        match self.walk {
            Walk::Lines => {
                let mut at = 0;
                loop {
                    // An empty range still covers one line: the one it is on.
                    if at >= within.end && at > within.start {
                        return;
                    }
                    let next = next_line_start(text, at);
                    let line = strip_line_ending(&text[at..next.unwrap_or(text.len())]);
                    let from = within.start.saturating_sub(at);
                    if from <= line.len()
                        && self
                            .scan_from(line, from, |range| {
                                if at + range.start > within.end {
                                    return ControlFlow::Break(false);
                                }
                                let found = Found {
                                    hay: line,
                                    hay_at: at,
                                    range,
                                };
                                match visit(found) {
                                    ControlFlow::Break(()) => ControlFlow::Break(true),
                                    ControlFlow::Continue(()) => ControlFlow::Continue(()),
                                }
                            })
                            .is_some_and(|stopped| stopped)
                    {
                        return;
                    }
                    match next {
                        Some(next) if next < text.len() => at = next,
                        _ => return,
                    }
                }
            }
            Walk::Whole | Walk::AcrossLines => {
                // The empty text after a by-line search's final newline is
                // past the last line, so only an unterminated text can match
                // at its very end.
                let phantom = self.walk == Walk::AcrossLines && text.ends_with(['\n', '\r']);
                self.scan_from(text, within.start, |range| {
                    let past = range.start > within.end
                        || (range.start == within.end
                            && !within.is_empty()
                            && (within.end < text.len() || phantom));
                    if past {
                        return ControlFlow::Break(());
                    }
                    visit(Found {
                        hay: text,
                        hay_at: 0,
                        range,
                    })
                });
            }
        }
    }

    /// Visit the matches in `hay` at or after `from`, honoring
    /// `first_per_line`; returns what `visit` broke with. After a kept match
    /// that filter resumes the search on the next line, so a long line's
    /// other matches are never even enumerated.
    fn scan_from<B>(
        &self,
        hay: &str,
        from: usize,
        mut visit: impl FnMut(Range<usize>) -> ControlFlow<B>,
    ) -> Option<B> {
        let mut at = from;
        let mut last_end = None;
        while at <= hay.len() {
            let m = self.regex.find_at(hay, at)?;
            // The `find_iter` rule: an empty match directly after the match
            // before it is the same place matched twice.
            if m.is_empty() && last_end == Some(m.end()) {
                at = m.end() + hay[m.end()..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            if let ControlFlow::Break(value) = visit(m.range()) {
                return Some(value);
            }
            at = m.end();
            last_end = Some(m.end());
            if self.first_per_line {
                at = at.max(next_line_start(hay, m.start())?);
                // The first match on a line is kept even if it starts where
                // the previous match ended.
                last_end = None;
            }
        }
        None
    }

    /// Enumerate up to `cap` matches in `text`, reporting ranges shifted by
    /// `base` (the buffer offset `text` was sliced from).
    ///
    /// An empty pattern matches at every character boundary; that is the
    /// caller's degenerate case to filter (the search session treats an empty
    /// pattern as an idle session, `docs/search.org`).
    pub fn find_all(&self, text: &str, base: usize, cap: usize) -> Matches {
        self.find_all_within(text, base, 0..text.len(), cap)
    }

    /// [`find_all`](Self::find_all) over the matches starting in `within`,
    /// a range of `text`, the rest of which is only context.
    pub(crate) fn find_all_within(
        &self,
        text: &str,
        base: usize,
        within: Range<usize>,
        cap: usize,
    ) -> Matches {
        // The uncancellable closure makes the None arm unreachable.
        self.gather(text, base, within, cap, || false)
            .unwrap_or(Matches {
                ranges: Vec::new(),
                clipped: false,
            })
    }

    /// [`find_all`](Self::find_all) with a cancellation probe checked between
    /// matches: a background scan superseded by further typing stops using
    /// its worker instead of enumerating to the end. Returns `None` when
    /// canceled. A matchless scan has no between-match check points, so its
    /// worst-case cancel latency is the full scan, an accepted gap that
    /// `docs/search.org` documents (scanning in windows would close it).
    pub fn find_all_cancellable(
        &self,
        text: &str,
        base: usize,
        cap: usize,
        cancelled: impl FnMut() -> bool,
    ) -> Option<Matches> {
        self.gather(text, base, 0..text.len(), cap, cancelled)
    }

    fn gather(
        &self,
        text: &str,
        base: usize,
        within: Range<usize>,
        cap: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Matches> {
        let mut ranges = Vec::new();
        let mut clipped = false;
        let mut aborted = false;
        self.scan(text, within, |found| {
            if cancelled() {
                aborted = true;
                return ControlFlow::Break(());
            }
            if ranges.len() == cap {
                clipped = true;
                return ControlFlow::Break(());
            }
            let m = found.absolute();
            ranges.push(base + m.start..base + m.end);
            ControlFlow::Continue(())
        });
        (!aborted).then_some(Matches { ranges, clipped })
    }

    /// The first match at or after absolute offset `from`. Searching with
    /// `find_at` keeps boundary assertions (`\b`, look-behind context) exact
    /// with respect to the text *before* `from`, unlike slicing there.
    pub fn find_first(&self, text: &str, base: usize, from: usize) -> Option<ByteRange> {
        let start = from.saturating_sub(base);
        if start > text.len() {
            return None;
        }
        let mut first = None;
        self.scan(text, start..text.len(), |found| {
            let m = found.absolute();
            first = Some(base + m.start..base + m.end);
            ControlFlow::Break(())
        });
        first
    }

    /// Build the replace-all batch: one delete + insert pair per match, in
    /// ascending order, with the replacement expanded per the spec's mode.
    /// Returns the ops and the match count. More than `cap` matches is an
    /// error (see [`MATCH_CAP`]).
    ///
    /// The pairs are pushed delete-before-insert at the same offset;
    /// `Buffer::apply`'s stable reverse-positional sort preserves that tie
    /// order, so each pair applies as delete-then-insert (a replacement).
    pub fn replace_ops(
        &self,
        text: &str,
        base: usize,
        replacement: &str,
        cap: usize,
    ) -> Result<(Vec<EditOp>, usize)> {
        self.replace_ops_within(text, base, 0..text.len(), replacement, cap)
    }

    /// [`replace_ops`](Self::replace_ops) over the matches starting in
    /// `within`, as [`find_all_within`](Self::find_all_within) finds them.
    pub(crate) fn replace_ops_within(
        &self,
        text: &str,
        base: usize,
        within: Range<usize>,
        replacement: &str,
        cap: usize,
    ) -> Result<(Vec<EditOp>, usize)> {
        // The uncancellable closure makes the None arm unreachable.
        self.gather_ops(text, base, within, replacement, cap, || false)
            .unwrap_or(Ok((Vec::new(), 0)))
    }

    /// [`replace_ops`](Self::replace_ops) with a cancellation probe checked
    /// between matches, for the background gather (docs/search.org): a gather
    /// whose command was canceled stops using its worker.
    /// Returns `None` when canceled; matchless-scan cancel latency is the
    /// same accepted gap as [`find_all_cancellable`](Self::find_all_cancellable).
    pub fn replace_ops_cancellable(
        &self,
        text: &str,
        base: usize,
        replacement: &str,
        cap: usize,
        cancelled: impl FnMut() -> bool,
    ) -> Option<Result<(Vec<EditOp>, usize)>> {
        self.gather_ops(text, base, 0..text.len(), replacement, cap, cancelled)
    }

    fn gather_ops(
        &self,
        text: &str,
        base: usize,
        within: Range<usize>,
        replacement: &str,
        cap: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Result<(Vec<EditOp>, usize)>> {
        let mut ops = Vec::new();
        let mut count = 0usize;
        let mut aborted = false;
        let mut over_cap = false;
        self.scan(text, within, |found| {
            if cancelled() {
                aborted = true;
                return ControlFlow::Break(());
            }
            if count == cap {
                over_cap = true;
                return ControlFlow::Break(());
            }
            let m = found.absolute();
            let mut end = m.end;
            if self.walk == Walk::AcrossLines && end == text.len() {
                end = m.start + strip_line_ending(&text[m.clone()]).len();
            }
            ops.push(EditOp::Delete {
                range: base + m.start..base + end,
            });
            ops.push(EditOp::Insert {
                at: base + m.start,
                text: self.expand(&found, replacement),
            });
            count += 1;
            ControlFlow::Continue(())
        });
        if aborted {
            return None;
        }
        if over_cap {
            return Some(Err(Error::TooManyMatches { cap }));
        }
        Some(Ok((ops, count)))
    }

    /// The text that replaces `found`.
    fn expand(&self, found: &Found<'_>, replacement: &str) -> String {
        if !self.expand_replacement || !replacement.contains('$') {
            return replacement.to_owned();
        }
        let mut dst = String::new();
        // A search from a match's own start finds that match again.
        if let Some(caps) = self.regex.captures_at(found.hay, found.range.start) {
            caps.expand(replacement, &mut dst);
        }
        dst
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn spec(pattern: &str) -> SearchSpec {
        SearchSpec {
            pattern: pattern.to_owned(),
            ..SearchSpec::default()
        }
    }

    fn regex_spec(pattern: &str) -> SearchSpec {
        SearchSpec {
            pattern: pattern.to_owned(),
            regex: true,
            ..SearchSpec::default()
        }
    }

    fn find(s: &SearchSpec, text: &str) -> Vec<ByteRange> {
        SearchQuery::compile(s)
            .unwrap()
            .find_all(text, 0, MATCH_CAP)
            .ranges
    }

    #[test]
    fn literal_matches_are_escaped() {
        assert_eq!(find(&spec("a.b"), "a.b axb"), vec![0..3]);
    }

    #[test]
    fn regex_mode_compiles_the_pattern() {
        assert_eq!(find(&regex_spec("a.b"), "a.b axb"), vec![0..3, 4..7]);
    }

    #[test]
    fn case_insensitive_flag() {
        let s = SearchSpec {
            case_insensitive: true,
            ..spec("foo")
        };
        assert_eq!(find(&s, "FOO foo Foo"), vec![0..3, 4..7, 8..11]);
    }

    #[test]
    fn whole_word_wraps_with_boundaries() {
        let s = SearchSpec {
            whole_word: true,
            ..spec("cat")
        };
        assert_eq!(find(&s, "cat concatenate cat."), vec![0..3, 16..19]);
    }

    #[test]
    fn whole_word_finds_punctuation_that_no_word_touches() {
        let s = SearchSpec {
            whole_word: true,
            ..spec("...")
        };
        assert_eq!(find(&s, "a...b\n... c"), vec![6..9]);
        let call = SearchSpec {
            whole_word: true,
            ..spec("f(")
        };
        assert_eq!(find(&call, "f() if() f(x)"), vec![0..2]);
    }

    #[test]
    fn whole_word_composes_with_regex_alternation() {
        let s = SearchSpec {
            whole_word: true,
            ..regex_spec("cat|dog")
        };
        // Without the (?:…) group each boundary would bind to one alternative
        // only.
        assert_eq!(find(&s, "catdog cat dog"), vec![7..10, 11..14]);
    }

    #[test]
    fn invalid_pattern_is_an_invalid_pattern_error() {
        let err = SearchQuery::compile(&regex_spec("(unclosed")).unwrap_err();
        assert!(matches!(err, Error::InvalidPattern { .. }));
    }

    #[test]
    fn offsets_are_bytes_across_multibyte_text() {
        // 'é' is two bytes; matches land on char boundaries in byte terms.
        assert_eq!(find(&spec("x"), "éxé x"), vec![2..3, 6..7]);
    }

    #[test]
    fn base_offset_shifts_ranges_to_buffer_coordinates() {
        let q = SearchQuery::compile(&spec("b")).unwrap();
        assert_eq!(q.find_all("abc", 10, MATCH_CAP).ranges, vec![11..12]);
    }

    #[test]
    fn empty_matches_advance_and_never_overlap() {
        let ranges = find(&regex_spec("a*"), "ba");
        // Empty at 0, then "a" at 1..2. The engine suppresses the empty
        // match at a preceding match's end, so empty and non-empty matches
        // are never adjacent.
        assert_eq!(ranges, vec![0..0, 1..2]);
        for pair in ranges.windows(2) {
            assert!(pair[0].end <= pair[1].start);
        }
    }

    #[test]
    fn cancellable_scan_stops_between_matches() {
        let q = SearchQuery::compile(&spec("a")).unwrap();
        let mut probes = 0;
        let result = q.find_all_cancellable(&"a".repeat(10), 0, MATCH_CAP, || {
            probes += 1;
            probes > 3
        });
        assert_eq!(result, None, "a flipped probe abandons the scan");
        assert!(probes <= 5, "cancellation observed between matches");

        let all = q.find_all_cancellable(&"a".repeat(10), 0, MATCH_CAP, || false);
        assert_eq!(all.map(|m| m.ranges.len()), Some(10));
    }

    #[test]
    fn cap_clips_and_reports() {
        let q = SearchQuery::compile(&spec("a")).unwrap();
        let m = q.find_all(&"a".repeat(10), 0, 3);
        assert_eq!(m.ranges.len(), 3);
        assert!(m.clipped);
        let all = q.find_all(&"a".repeat(10), 0, MATCH_CAP);
        assert!(!all.clipped);
    }

    #[test]
    fn find_first_respects_boundary_context_before_from() {
        let s = SearchSpec {
            whole_word: true,
            ..spec("cat")
        };
        let q = SearchQuery::compile(&s).unwrap();
        // From inside "concatenate": the 'cat' at offset 3 is not
        // word-bounded, and find_at can see that because the full text is
        // the haystack; a slice-at-`from` search would falsely match it.
        assert_eq!(q.find_first("concatenate cat", 0, 3), Some(12..15));
    }

    #[test]
    fn find_first_past_the_end_is_none() {
        let q = SearchQuery::compile(&spec("a")).unwrap();
        assert_eq!(q.find_first("aaa", 0, 7), None);
    }

    #[test]
    fn replace_ops_expand_captures_in_regex_mode() {
        let q = SearchQuery::compile(&regex_spec(r"(\w+)@(\w+)")).unwrap();
        let (ops, count) = q.replace_ops("a@b", 0, "$2@$1", MATCH_CAP).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            ops,
            vec![
                EditOp::Delete { range: 0..3 },
                EditOp::Insert {
                    at: 0,
                    text: "b@a".into()
                },
            ]
        );
    }

    #[test]
    fn first_per_line_keeps_one_match_per_line() {
        let s = SearchSpec {
            pattern: "a".to_owned(),
            first_per_line: true,
            ..SearchSpec::default()
        };
        let q = SearchQuery::compile(&s).unwrap();
        let text = "aa a\nbab\n\na";
        let found = q.find_all(text, 0, 100);
        assert_eq!(found.ranges, vec![0..1, 6..7, 10..11]);
        let (ops, count) = q.replace_ops(text, 0, "X", 100).unwrap();
        assert_eq!(count, 3);
        assert_eq!(ops.len(), 6, "one delete+insert pair per kept match");
        // Without the flag every `a` is a match.
        let all = SearchQuery::compile(&spec("a"))
            .unwrap()
            .find_all(text, 0, 100);
        assert_eq!(all.ranges.len(), 5);
    }

    /// A kept match sends the scan to the next line, so its cost does not
    /// depend on how many matches the rest of the line holds: the probe runs
    /// once for each one looked at.
    #[test]
    fn first_per_line_looks_at_one_match_per_line() {
        let s = SearchSpec {
            first_per_line: true,
            ..spec("a")
        };
        let text = format!("{0}\n{0}\n", "a".repeat(10_000));
        let mut probes = 0;
        let found = SearchQuery::compile(&s)
            .unwrap()
            .find_all_cancellable(&text, 0, MATCH_CAP, || {
                probes += 1;
                false
            })
            .unwrap();
        assert_eq!(found.ranges, vec![0..1, 10_001..10_002]);
        assert!(probes <= 5, "{probes} probes for two lines");
    }

    #[test]
    fn anchors_match_at_every_line() {
        assert_eq!(find(&regex_spec("^"), "a\nb"), vec![0..0, 2..2]);
        assert_eq!(find(&regex_spec("a$"), "a\na\nab"), vec![0..1, 2..3]);
        assert_eq!(find(&regex_spec("^b"), "ab\nb"), vec![3..4]);
        let q = SearchQuery::compile(&regex_spec("^b")).unwrap();
        assert_eq!(q.find_first("ab\nb", 0, 1), Some(3..4));
    }

    /// `$` stops before a `\r\n` and never between its two bytes.
    #[test]
    fn anchors_treat_crlf_as_one_line_ending() {
        assert_eq!(find(&regex_spec("$"), "a\r\nb\r\n"), vec![1..1, 4..4, 6..6]);
        assert_eq!(find(&regex_spec("a.*$"), "ab\r\nc"), vec![0..2]);
    }

    fn replaced(s: &SearchSpec, text: &str, with: &str) -> String {
        let mut buf = crate::buffer::Buffer::from(text);
        buf.replace_all(s, with, None).unwrap();
        buf.text()
    }

    /// With `by_line` a line is its text without its ending, the empty tail
    /// after a final newline is no line, and only a spelled newline crosses
    /// lines.
    #[test]
    fn by_line_keeps_to_the_text_of_each_line() {
        let by_line = |pattern: &str| SearchSpec {
            by_line: true,
            ..regex_spec(pattern)
        };
        for (pattern, text, with, want) in [
            ("$", "a\nb\n", "!", "a!\nb!\n"),
            ("$", "a\r\nb\r\n", "!", "a!\r\nb!\r\n"),
            ("^", "a\n\nb", "> ", "> a\n> \n> b"),
            (r"\s+$", "a \n\n\nb\t\n", "", "a\n\n\nb\n"),
            (r"[^a]+", "ab\ncd\n", "-", "a-\n-\n"),
            (r"a\nb", "a\r\nb\n", "x", "x\n"),
            (r"b\s*\n", "b \n\nc\n", "-", "-\nc\n"),
            (r"[^x]*\n", "ab\ncd\n", "", "\n"),
            (r"\n", "a\nb\n", ",", "a,b,\n"),
            (r"[,\n]", "a,b\nc", ";", "a;b;c"),
        ] {
            assert_eq!(
                replaced(&by_line(pattern), text, with),
                want,
                "{pattern:?} on {text:?}"
            );
        }
        // Without it a class that includes the newline matches it.
        assert_eq!(replaced(&regex_spec(r"\s+$"), "a \n\nb", ""), "a\nb");
    }

    #[test]
    fn widened_patterns_leave_escapes_and_classes_as_they_mean() {
        assert_eq!(
            widen_newlines(r"a\\n[^\]x]"),
            None,
            "an escaped backslash, then n"
        );
        assert_eq!(widen_newlines(r"a\n").as_deref(), Some(r"a(?:\r\n?|\n)"));
        for pattern in [
            r"[]a]\n",
            r"[^]a]\n",
            r"[\n\s]\n",
            r"\W\D[^\s,]\n",
            "[[:space:]]\n",
        ] {
            let widened = widen_newlines(pattern).unwrap();
            assert!(
                Regex::new(&widened).is_ok(),
                "{pattern:?} became {widened:?}"
            );
        }
        let not_bracket = Regex::new(&widen_newlines(r"^[^]a]\n").unwrap()).unwrap();
        assert!(not_bracket.is_match("b\n"));
        assert!(!not_bracket.is_match("]\n") && !not_bracket.is_match("a\n"));
    }

    #[test]
    fn replace_is_verbatim_in_literal_mode() {
        let q = SearchQuery::compile(&spec("x")).unwrap();
        let (ops, _) = q.replace_ops("x", 0, "$1", MATCH_CAP).unwrap();
        assert_eq!(
            ops[1],
            EditOp::Insert {
                at: 0,
                text: "$1".into()
            }
        );
    }

    #[test]
    fn replace_ops_over_cap_is_an_error() {
        let q = SearchQuery::compile(&spec("a")).unwrap();
        let err = q.replace_ops(&"a".repeat(5), 0, "b", 4).unwrap_err();
        assert!(matches!(err, Error::TooManyMatches { cap: 4 }));
    }

    #[test]
    fn cancellable_replace_ops_stop_between_matches() {
        let q = SearchQuery::compile(&spec("a")).unwrap();
        let mut probes = 0;
        let result = q.replace_ops_cancellable(&"a".repeat(10), 0, "b", MATCH_CAP, || {
            probes += 1;
            probes > 3
        });
        assert!(result.is_none(), "a flipped probe abandons the gather");
        assert!(probes <= 5, "cancellation observed between matches");

        let all = q.replace_ops_cancellable(&"a".repeat(10), 0, "b", MATCH_CAP, || false);
        assert_eq!(all.unwrap().unwrap().1, 10);
    }

    /// p50 of `runs` timed executions of `f`, in microseconds.
    fn p50_us(runs: usize, mut f: impl FnMut()) -> u128 {
        let mut samples: Vec<u128> = (0..runs)
            .map(|_| {
                let t = std::time::Instant::now();
                f();
                t.elapsed().as_micros()
            })
            .collect();
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    /// Per-size cost of the materializing copy (`TextStore::slice`) versus the
    /// regex scan over it, to set `SEARCH_SYNC_MAX` from measurements. Run it
    /// again when the engine strategy changes; `docs/search.org` quotes the
    /// figures.
    ///
    /// `cargo test -p iota-core --release measure_search -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_search() {
        use crate::textstore::{RopeyStore, TextStore};

        // Sparse matches (one hit line in 40): the harness measures scan
        // cost, not MATCH_CAP clipping. A hit-per-line corpus saturates the
        // cap at large sizes and understates the scan.
        let filler = "The widget registry applies each damage plan entry in \
                      order and returns one span table per painted line.\n";
        let hit = "frobnicate(registry, plan) returns spans@offsets here.\n";
        let queries: Vec<(&str, SearchQuery)> = vec![
            (
                "literal",
                SearchQuery::compile(&spec("frobnicate")).unwrap(),
            ),
            (
                "word-regex",
                SearchQuery::compile(&regex_spec(r"\bfrob\w*\b")).unwrap(),
            ),
            (
                "no-literal",
                SearchQuery::compile(&regex_spec(r"[a-z]+@[a-z]+")).unwrap(),
            ),
        ];

        for size_kib in [64usize, 256, 1024, 4096] {
            let mut text = String::new();
            let mut lines = 0usize;
            while text.len() < size_kib * 1024 {
                text.push_str(if lines.is_multiple_of(40) {
                    hit
                } else {
                    filler
                });
                lines += 1;
            }
            let store = RopeyStore::from_text(&text);
            let runs = 30;

            let copy = p50_us(runs, || {
                std::hint::black_box(store.slice(0..store.len_bytes()));
            });
            println!("{size_kib:>5} KiB  copy {copy:>6} µs");
            for (label, q) in &queries {
                let scan = p50_us(runs, || {
                    std::hint::black_box(q.find_all(&text, 0, MATCH_CAP));
                });
                println!("{size_kib:>5} KiB  scan/{label} {scan:>6} µs");
            }
        }
    }

    #[test]
    fn a_dot_stops_before_either_half_of_a_line_ending() {
        let s = regex_spec("b.*");
        assert_eq!(find(&s, "ab c\r\nd"), vec![1..4]);
        assert_eq!(find(&s, "ab c\rd"), vec![1..4]);
        // Multi-line anchors sit at the same breaks.
        assert_eq!(
            find(&regex_spec("(?m)c$"), "c\r\nc\rc\nxc"),
            vec![0..1, 3..4, 5..6, 8..9]
        );
        assert_eq!(
            find(&regex_spec("(?m)^c"), "c\r\nc\rc\nxc"),
            vec![0..1, 3..4, 5..6]
        );
    }

    #[test]
    fn first_per_line_counts_lines_as_the_buffer_does() {
        let s = SearchSpec {
            first_per_line: true,
            ..spec("a")
        };
        assert_eq!(find(&s, "aa\raa\r\naa\naa"), vec![0..1, 3..4, 7..8, 10..11]);
        assert_eq!(find(&s, "a\u{c}a\u{2028}a"), vec![0..1]);
        // Both halves of a CRLF belong to the line it ends.
        let s = SearchSpec {
            first_per_line: true,
            ..regex_spec(r"\s")
        };
        assert_eq!(find(&s, "a b\r\nc"), vec![1..2]);
    }

    #[test]
    fn by_line_takes_a_lone_cr_for_a_line_ending() {
        let by_line = |pattern: &str| SearchSpec {
            by_line: true,
            ..regex_spec(pattern)
        };
        assert_eq!(
            find(&by_line(r"\s+$"), "a \rb \r\nc \n"),
            vec![1..2, 4..5, 8..9]
        );
        assert_eq!(find(&by_line("^"), "a\rb\r"), vec![0..0, 2..2]);
        assert_eq!(
            find(&by_line(r"a\n"), "a\ra\r\na\n"),
            vec![0..2, 2..5, 5..7]
        );
    }
}
