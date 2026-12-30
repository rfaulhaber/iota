//! Search over buffer text (`docs/search.org`, DESIGN §14).
//!
//! Query compilation and execution are Rust; Lua supplies specs and consumes
//! match ranges in bulk. Execution materializes the searched range via
//! [`TextStore::slice`] and runs the `regex` engine over the copy (decision
//! S-1): the copy is bounded by the same size threshold that bounds scan
//! time, and the named contingencies (a version-keyed text cache,
//! `regex-cursor`) stay unbuilt until the `measure_search` harness says
//! otherwise.
//!
//! All positions are absolute byte offsets into the buffer; a query executed
//! over a sub-range reports matches in buffer coordinates. Searching a
//! sub-range treats its edges as text boundaries (`\b`, `^`, `$` anchor at
//! the slice edge) — acceptable v1 semantics, noted in `docs/search.org` §3.

use regex::{Regex, RegexBuilder};

use crate::edit::{ByteRange, EditOp};
use crate::error::{Error, Result};

/// Cap on enumerated matches (kin to MC-6's edit-count threshold): a clipped
/// set still counts, navigates, and highlights, but refuses replace-all —
/// silently replacing a knowingly-incomplete match set would be a lie (S-6).
pub const MATCH_CAP: usize = 10_000;

/// A search query — the boundary type between Lua and the engine
/// (`docs/search.org` §2.1). Plain data; compile with [`SearchQuery::compile`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchSpec {
    pub pattern: String,
    /// `false` → the pattern is literal text (escaped before compilation).
    pub regex: bool,
    pub case_insensitive: bool,
    /// Match only at word boundaries (the compiled pattern is wrapped as
    /// `\b(?:pattern)\b`; the regex crate's `\b` is Unicode-aware).
    pub whole_word: bool,
    /// Keep only the first match on each line — vim's `:s` without the `g`
    /// flag (docs/keybinding_packages.org §4.2). A line ends where the
    /// buffer's do: at LF, CRLF or a lone CR. A match that itself spans lines
    /// counts for the line it starts on.
    pub first_per_line: bool,
}

/// The result of enumerating matches: absolute, non-overlapping byte ranges
/// in ascending order. `find_iter` semantics guarantee an empty match
/// advances one character, so ranges never coincide; adjacency
/// (`end == start`) is legal and — deliberately — exactly what
/// [`Buffer::apply`](crate::buffer::Buffer::apply)'s overlap rule permits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matches {
    pub ranges: Vec<ByteRange>,
    /// True when enumeration stopped at the cap; the set is a prefix.
    pub clipped: bool,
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
}

/// Whether a match starting at `start` shares its line with the previous
/// kept match — the `first_per_line` filter. `prev_start` is that match's
/// start; a line break anywhere between the two starts puts them on different
/// lines.
fn same_line_as(text: &str, prev_start: Option<usize>, start: usize) -> bool {
    let Some(prev) = prev_start else {
        return false;
    };
    let between = &text[prev..start];
    // A match on the LF of a CRLF is still on the line that CRLF ends.
    let between = match between.strip_suffix('\r') {
        Some(rest) if text[start..].starts_with('\n') => rest,
        _ => between,
    };
    !between.contains(['\n', '\r'])
}

impl SearchQuery {
    pub fn compile(spec: &SearchSpec) -> Result<SearchQuery> {
        let mut pattern = if spec.regex {
            spec.pattern.clone()
        } else {
            regex::escape(&spec.pattern)
        };
        if spec.whole_word {
            pattern = format!(r"\b(?:{pattern})\b");
        }
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(spec.case_insensitive)
            // `.` and the line anchors end a line where the buffer does; the
            // default takes the CR of a CRLF for the line's last character.
            .crlf(true)
            .build()
            .map_err(|e| Error::InvalidPattern {
                message: e.to_string(),
            })?;
        Ok(SearchQuery {
            regex,
            expand_replacement: spec.regex,
            first_per_line: spec.first_per_line,
        })
    }

    /// Enumerate up to `cap` matches in `text`, reporting ranges shifted by
    /// `base` (the buffer offset `text` was sliced from).
    ///
    /// An empty pattern matches at every character boundary; that is the
    /// caller's degenerate case to filter (the search session treats an empty
    /// pattern as an idle session, `docs/search.org` §12).
    pub fn find_all(&self, text: &str, base: usize, cap: usize) -> Matches {
        // The uncancellable closure makes the None arm unreachable.
        self.find_all_cancellable(text, base, cap, || false)
            .unwrap_or(Matches {
                ranges: Vec::new(),
                clipped: false,
            })
    }

    /// [`find_all`](Self::find_all) with a cancellation probe checked between
    /// matches (S-12): a background scan superseded by further typing stops
    /// burning its worker instead of enumerating to the end. Returns `None`
    /// when cancelled. A matchless scan has no between-match check points, so
    /// its worst-case cancel latency is the full scan — the accepted gap
    /// `docs/search.org` §7 documents (windowed scanning is the contingency).
    pub fn find_all_cancellable(
        &self,
        text: &str,
        base: usize,
        cap: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Matches> {
        let mut ranges = Vec::new();
        let mut clipped = false;
        let mut last_kept = None;
        for m in self.regex.find_iter(text) {
            if cancelled() {
                return None;
            }
            if self.first_per_line && same_line_as(text, last_kept, m.start()) {
                continue;
            }
            if ranges.len() == cap {
                clipped = true;
                break;
            }
            last_kept = Some(m.start());
            ranges.push(base + m.start()..base + m.end());
        }
        Some(Matches { ranges, clipped })
    }

    /// The first match at or after absolute offset `from`. Searching with
    /// `find_at` keeps boundary assertions (`\b`, look-behind context) exact
    /// with respect to the text *before* `from`, unlike slicing there.
    pub fn find_first(&self, text: &str, base: usize, from: usize) -> Option<ByteRange> {
        let start = from.saturating_sub(base);
        if start > text.len() {
            return None;
        }
        self.regex
            .find_at(text, start)
            .map(|m| base + m.start()..base + m.end())
    }

    /// Build the replace-all batch: one delete + insert pair per match, in
    /// ascending order, with the replacement expanded per the spec's mode.
    /// Returns the ops and the match count. More than `cap` matches is an
    /// error — see [`MATCH_CAP`].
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
        // The uncancellable closure makes the None arm unreachable.
        self.replace_ops_cancellable(text, base, replacement, cap, || false)
            .unwrap_or(Ok((Vec::new(), 0)))
    }

    /// [`replace_ops`](Self::replace_ops) with a cancellation probe checked
    /// between matches (S-12), for the background gather (docs/search.org
    /// §8.1): a gather whose command was cancelled stops burning its worker.
    /// Returns `None` when cancelled; matchless-scan cancel latency is the
    /// same accepted gap as [`find_all_cancellable`](Self::find_all_cancellable).
    pub fn replace_ops_cancellable(
        &self,
        text: &str,
        base: usize,
        replacement: &str,
        cap: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Result<(Vec<EditOp>, usize)>> {
        let mut ops = Vec::new();
        let mut count = 0usize;
        let mut last_kept = None;
        for caps in self.regex.captures_iter(text) {
            if cancelled() {
                return None;
            }
            // `get(0)` is the whole match and always present.
            let Some(m) = caps.get(0) else { continue };
            if self.first_per_line && same_line_as(text, last_kept, m.start()) {
                continue;
            }
            if count == cap {
                return Some(Err(Error::TooManyMatches { cap }));
            }
            last_kept = Some(m.start());
            let new_text = if self.expand_replacement {
                let mut dst = String::new();
                caps.expand(replacement, &mut dst);
                dst
            } else {
                replacement.to_owned()
            };
            ops.push(EditOp::Delete {
                range: base + m.start()..base + m.end(),
            });
            ops.push(EditOp::Insert {
                at: base + m.start(),
                text: new_text,
            });
            count += 1;
        }
        Some(Ok((ops, count)))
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
    fn whole_word_composes_with_regex_alternation() {
        let s = SearchSpec {
            whole_word: true,
            ..regex_spec("cat|dog")
        };
        // Without the (?:…) group the \b would bind to one alternative only.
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
        // match at a preceding match's end entirely, so empty and non-empty
        // matches are never even adjacent.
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

    /// The S-1/S-2 measurement harness: per-size cost of the materializing
    /// copy (`TextStore::slice`) versus the regex scan over it, to place
    /// `SEARCH_SYNC_MAX` on evidence rather than intuition (the TS-7 lesson).
    /// Permanent, like `measure_highlight_phases`; re-run when SR-5 lands or
    /// the engine strategy changes. Results live in `docs/search.org` §7.
    ///
    /// `cargo test -p iota-core --release measure_search -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_search() {
        use crate::textstore::{RopeyStore, TextStore};

        // Sparse matches (one hit line in 40): the harness measures scan
        // cost, not MATCH_CAP clipping — a hit-per-line corpus saturates the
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
}
