//! The completion candidate engine (`docs/completion.org` CP-4, §5).
//!
//! A session's candidates are stored here, on the Rust side. Lua sees one
//! page at policy moments, and the popup-open keystroke path re-ranks without
//! crossing the boundary per candidate. Fuzzy matching is `nucleo-matcher`
//! wrapped as a primitive (as with the `regex` crate, after S-1): an engine
//! dependency whose types never appear in the public surface.
//!
//! The store is built around appending a batch, re-querying and reading a
//! page. Sources push batches as they arrive (synchronous ones at open,
//! parked ones on resume, CS-3), the sweep re-queries against the moving
//! prefix, and the panel reads the ranked head. Match *positions* are
//! computed on demand for visible rows only, because scoring 10 000
//! candidates is a per-keystroke cost while extracting indices for ten rows
//! is a per-repaint one.

use std::collections::HashSet;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// Per-session candidate cap, following `MATCH_CAP`. Batches beyond it are
/// dropped at arrival (sources run in priority order, so higher-priority
/// batches survive preferentially), and the panel footer reports the clip
/// (the `DIAGNOSTIC_CAP` convention).
///
/// Derived from the CP-11 gates (`measure_completion`, 2026-08-25) and, like
/// `DIAGNOSTIC_CAP`, from the linear *install* cost, not steady-state use.
/// An LSP batch install costs ~3.6 µs per item in boundary crossing
/// (JSON → Lua → Rust per candidate), so 4 000 fits the 16.7 ms frame
/// with ~15% headroom and 5 000 would not. The per-keystroke re-rank
/// (~82 ns/candidate worst-case) costs +0.33 ms here. That is inside the
/// composed ≤1 ms keystroke class with ~30% headroom on the dogfood
/// baseline, and on its own it would have allowed nearly twice this cap.
pub const CANDIDATE_CAP: usize = 4_000;

/// The most distinct words one buffer-word scan serves, and the most it ever
/// converts across the boundary (§6).
///
/// Kept separate from [`CANDIDATE_CAP`], even at the same value, because it
/// limits something else. The cap is the store's *contention* policy (which
/// candidates survive a full store), and admission by priority already
/// settles that. This limit bounds one source's own scan and the boundary
/// crossing that scan causes: a buffer with a million distinct words must not
/// cost a million allocations and a million Lua rows before admission drops
/// all but a handful. Raising the cap therefore does not oblige the word
/// source to offer more.
pub const WORD_CANDIDATE_LIMIT: usize = 4_000;

/// Words scanned between cancellation-token checks in
/// [`collect_words_cancellable`] (the `find_all_cancellable` convention). The
/// checks are batched because a word boundary costs a few nanoseconds and the
/// token is a shared atomic.
const WORDS_PER_CANCEL_CHECK: usize = 1_024;

/// The one word predicate of completion (CP-3).
///
/// The engine's `__prefix_start` scan walks back over it, the sweep's
/// liveness check tests it, and [`collect_words`] splits on it, so a
/// session's prefix, its lifetime and the words a buffer offers agree on
/// where a word begins. A narrower scan class would offer `na` and `ve` for
/// `naïve`, fragments the anchor could never match (docs/completion.org §12).
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Distinct words of `text` in buffer order: the buffer-word source's scan
/// (§6).
///
/// It runs on the Rust side, so a large buffer costs one pass and one
/// boundary crossing instead of a whole-rope materialization, a `gmatch` loop
/// and a `seen` table in Lua.
///
/// Words under `min_len` bytes are skipped, as is the one equal to `exclude`
/// (the prefix being typed, since completing a token to itself is noise). At
/// most `limit` words come back. The flag says that a further distinct word
/// existed, and the panel's `(clipped)` footer reports it.
pub fn collect_words(
    text: &str,
    min_len: usize,
    exclude: Option<&str>,
    limit: usize,
) -> (Vec<String>, bool) {
    // The token never fires, so the scan always reaches a result.
    collect_words_cancellable(text, min_len, exclude, limit, || false).unwrap_or_default()
}

/// [`collect_words`] for a worker: `None` once `cancelled` says the gather's
/// command is gone, so a scan over a large snapshot stops once its result is
/// no longer wanted (S-12).
pub fn collect_words_cancellable(
    text: &str,
    min_len: usize,
    exclude: Option<&str>,
    limit: usize,
    cancelled: impl Fn() -> bool,
) -> Option<(Vec<String>, bool)> {
    let mut words: Vec<String> = Vec::new();
    // Borrows `text`, and holds at most `limit + 1` entries: the scan
    // returns on the first distinct word past the limit.
    let mut seen: HashSet<&str> = HashSet::new();
    let mut scanned: usize = 0;
    for word in text.split(|c: char| !is_word_char(c)) {
        if word.is_empty() {
            continue;
        }
        scanned += 1;
        if scanned.is_multiple_of(WORDS_PER_CANCEL_CHECK) && cancelled() {
            return None;
        }
        if word.len() < min_len || Some(word) == exclude || !seen.insert(word) {
            continue;
        }
        if words.len() == limit {
            // This word is one more than the limit can serve, so something is
            // lost. Checking here, not when the list fills, avoids reporting
            // a clip for a scan that ends exactly at the limit.
            return Some((words, true));
        }
        words.push(word.to_owned());
    }
    Some((words, false))
}

/// One completion candidate as a source produced it (CP-4).
///
/// `label` is what the panel shows. Matching runs against
/// `filter_text | label`, ranking ties break on `sort_text | label`, and
/// accept inserts `insert_text | label`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Candidate {
    pub label: String,
    /// Short classifier column ("fn", "mod", …), painted as
    /// `completion.kind`.
    pub kind: Option<String>,
    /// Trailing annotation column, painted as `completion.detail`.
    pub detail: Option<String>,
    /// Registered name of the producing source, for messages and debugging.
    pub source: Option<String>,
    pub sort_text: Option<String>,
    pub filter_text: Option<String>,
    /// The source's registration priority: ranks after match score, before
    /// `sort_text` (CP-4). Higher ranks earlier.
    pub priority: i64,
    /// What accept inserts when it differs from the label (an LSP
    /// `textEdit.newText` / `insertText`, snippet-stripped per CP-8).
    pub insert_text: Option<String>,
    /// Bytes immediately *before* the session anchor that accept's
    /// replacement also covers. This is half of the engine form of CP-4's
    /// `edit_range`, used for a server `textEdit` that starts before the
    /// anchor (CP-9) or for a path source's dot-file basename (CS-4).
    pub extend_left: u32,
    /// Bytes immediately *after* the caret that accept's replacement also
    /// covers. This is the other half, used for a replace-mode `textEdit`
    /// whose range ends past the request head and so replaces the rest of the
    /// word the caret is in (CP-9).
    ///
    /// The two fields are byte counts, not a range, because both ends are
    /// derived again from live positions at accept time: the left count from
    /// the session anchor's mark, the right count from the primary head.
    /// Typing between the request and the accept is an insertion at the
    /// caret, so it moves the head and leaves both spans intact.
    pub extend_right: u32,
    /// Byte offset into the accepted text where the caret lands (a stripped
    /// snippet's `$0`, CP-8); `None` means after the inserted text.
    pub caret_offset: Option<u32>,
    /// Opaque backing reference for resolve-at-accept (CP-9): the producing
    /// layer's `(batch, index)` into state the engine never inspects.
    pub data: Option<(u64, u32)>,
}

impl Candidate {
    fn match_target(&self) -> &str {
        self.filter_text.as_deref().unwrap_or(&self.label)
    }

    fn sort_key(&self) -> &str {
        self.sort_text.as_deref().unwrap_or(&self.label)
    }
}

/// One entry of the ranked view: an index into the store's items plus the
/// score that placed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankedMatch {
    pub item: usize,
    pub score: u32,
}

/// The per-session candidate store.
///
/// Rank order (CP-4): match score, then source priority, then
/// `sort_text | label`, then insertion order. The last tiebreak makes the
/// order total, so equal candidates keep their arrival (priority-ordered)
/// positions.
///
/// *Admission* at [`CANDIDATE_CAP`] must follow priority too (§9), because
/// sources do not arrive in priority order in wall-clock time: the cheap
/// local ones return synchronously, and the ranked-first ones park on a
/// round trip. First-come-first-served would therefore let a large
/// low-priority batch fill the store before the batch the user wants
/// arrives. A batch takes the free slots, then evicts incumbents of
/// *strictly lower* priority (lowest first, latest-inserted first within a
/// priority) for whatever is left over, and the remainder is dropped. At
/// equal priority the incumbent stays: a second batch at the same rank has no
/// claim on slots already taken, and letting it evict would make the store
/// churn on ties.
pub struct CandidateStore {
    items: Vec<Candidate>,
    /// Sources whose *current* contribution is short of what they offered:
    /// candidates were dropped at admission, evicted by a better batch, or
    /// clipped before they ever reached the store
    /// ([`CandidateStore::mark_clipped`]). The set is per source so that
    /// `replace_batch` can retract that source's entry: a source that
    /// re-serves a batch that fits leaves no clip behind.
    clipped: HashSet<Option<String>>,
    matcher: Matcher,
    pattern: Pattern,
    query: String,
    ranked: Vec<RankedMatch>,
    /// Scratch for `Utf32Str` conversion, reused across candidates.
    haystack: Vec<char>,
}

impl Default for CandidateStore {
    fn default() -> Self {
        // `prefer_prefix` biases toward matches at the candidate's start,
        // which suits completion: a prefix the user typed should beat an
        // equal-length scatter. It is not the picker default.
        let mut config = Config::DEFAULT;
        config.prefer_prefix = true;
        CandidateStore {
            items: Vec::new(),
            clipped: HashSet::new(),
            matcher: Matcher::new(config),
            pattern: Pattern::default(),
            query: String::new(),
            ranked: Vec::new(),
            haystack: Vec::new(),
        }
    }
}

impl CandidateStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admit a source's batch under the cap rule on [`CandidateStore`], and
    /// re-rank against the current query.
    ///
    /// Batches are rare (session open, a parked source resuming) compared
    /// with queries (every popup-open keystroke), so a full rescore here
    /// keeps the code simple and costs nothing on a hot path. The selection
    /// below is one pass over the incumbents and one `retain` for the same
    /// reason.
    pub fn push_batch(&mut self, batch: impl IntoIterator<Item = Candidate>) {
        let incoming: Vec<Candidate> = batch.into_iter().collect();
        let free = CANDIDATE_CAP.saturating_sub(self.items.len());
        if incoming.len() <= free {
            self.items.extend(incoming);
            self.rescore();
            return;
        }

        // Everything past the free slots competes, best first, so that when
        // an oversized mixed batch wins evictions, its highest-ranked members
        // get the slots. Arrival order breaks ties.
        let mut contenders: Vec<usize> = (free..incoming.len()).collect();
        contenders.sort_by(|&a, &b| {
            incoming[b]
                .priority
                .cmp(&incoming[a].priority)
                .then_with(|| a.cmp(&b))
        });
        // Incumbents are offered for eviction worst first: lowest priority,
        // and within a priority the latest arrival, which is the one that has
        // been on screen for the least time.
        let mut offered: Vec<usize> = (0..self.items.len()).collect();
        let items = &self.items;
        offered.sort_by(|&a, &b| {
            items[a]
                .priority
                .cmp(&items[b].priority)
                .then_with(|| b.cmp(&a))
        });

        let mut evicted = vec![false; self.items.len()];
        let mut admitted = vec![false; incoming.len()];
        admitted[..free].fill(true);
        let mut lost: Vec<Option<String>> = Vec::new();
        let mut next = 0;
        for contender in contenders {
            match offered.get(next) {
                Some(&incumbent)
                    if self.items[incumbent].priority < incoming[contender].priority =>
                {
                    evicted[incumbent] = true;
                    lost.push(self.items[incumbent].source.clone());
                    next += 1;
                    admitted[contender] = true;
                }
                // `offered` runs worst-first, so once the best incumbent
                // still standing outranks this contender it outranks every
                // later (lower-priority) one too.
                _ => lost.push(incoming[contender].source.clone()),
            }
        }

        let mut index = 0;
        self.items.retain(|_| {
            let keep = !evicted[index];
            index += 1;
            keep
        });
        for (i, candidate) in incoming.into_iter().enumerate() {
            if admitted[i] {
                self.items.push(candidate);
            }
        }
        self.clipped.extend(lost);
        self.rescore();
    }

    /// Replace `source`'s previous batch with `batch` and re-rank.
    ///
    /// This is the CP-9 `isIncomplete` re-query path, where appending would
    /// duplicate every re-served candidate. Candidates from other sources keep
    /// their positions relative to each other. The admission rule runs as on
    /// any push, over slots this source's own outgoing batch has just freed.
    pub fn replace_batch(&mut self, source: &str, batch: impl IntoIterator<Item = Candidate>) {
        self.items
            .retain(|candidate| candidate.source.as_deref() != Some(source));
        self.clipped.retain(|lost| lost.as_deref() != Some(source));
        self.push_batch(batch);
    }

    /// Record that `source` lost candidates it would otherwise have served,
    /// somewhere the store cannot see it: a source that bounded its own
    /// scan, or a response truncated before conversion. Reads back through
    /// [`CandidateStore::clipped`] like any admission loss, and is retracted
    /// by that source's next `replace_batch`.
    pub fn mark_clipped(&mut self, source: Option<&str>) {
        self.clipped.insert(source.map(str::to_owned));
    }

    /// Re-rank against `query` — the sweep's per-keystroke call. A prefix in
    /// a buffer is word characters only (CP-3 kills a session on anything
    /// else), so none of the syntax `Pattern::parse` reserves (`^`/`$`/`!`/`'`,
    /// whitespace atoms) occurs in it and it is matched literally. One typed
    /// at the command line may hold any character, a buffer's name spaces too:
    /// there each word matches on its own, and the reserved characters keep
    /// their meaning.
    pub fn set_query(&mut self, query: &str) {
        if query == self.query {
            return;
        }
        query.clone_into(&mut self.query);
        self.pattern
            .reparse(query, CaseMatching::Smart, Normalization::Smart);
        self.rescore();
    }

    fn rescore(&mut self) {
        self.ranked.clear();
        if self.query.is_empty() {
            // Empty prefix is legal (§9: manual trigger before a word):
            // everything matches at score zero and priority order decides.
            self.ranked
                .extend((0..self.items.len()).map(|item| RankedMatch { item, score: 0 }));
        } else {
            for (item, candidate) in self.items.iter().enumerate() {
                let haystack = Utf32Str::new(candidate.match_target(), &mut self.haystack);
                if let Some(score) = self.pattern.score(haystack, &mut self.matcher) {
                    self.ranked.push(RankedMatch { item, score });
                }
            }
        }
        let items = &self.items;
        self.ranked.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| items[b.item].priority.cmp(&items[a.item].priority))
                .then_with(|| items[a.item].sort_key().cmp(items[b.item].sort_key()))
                .then_with(|| a.item.cmp(&b.item))
        });
    }

    /// Matched character positions (indices into the label's chars, sorted,
    /// deduplicated) for one item, which the panel draws in bold.
    ///
    /// Empty when there is no query, or when matching ran against a
    /// `filter_text` that is not the label (positions into text the panel
    /// does not show would be meaningless).
    pub fn match_positions(&mut self, item: usize) -> Vec<u32> {
        let Some(candidate) = self.items.get(item) else {
            return Vec::new();
        };
        if self.query.is_empty()
            || candidate
                .filter_text
                .as_deref()
                .is_some_and(|filter| filter != candidate.label)
        {
            return Vec::new();
        }
        let mut indices = Vec::new();
        let haystack = Utf32Str::new(&candidate.label, &mut self.haystack);
        if self
            .pattern
            .indices(haystack, &mut self.matcher, &mut indices)
            .is_none()
        {
            return Vec::new();
        }
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    /// The ranked view over the current query, best first.
    pub fn ranked(&self) -> &[RankedMatch] {
        &self.ranked
    }

    pub fn candidate(&self, item: usize) -> Option<&Candidate> {
        self.items.get(item)
    }

    /// Whether any source's current contribution is short of what it
    /// offered.
    ///
    /// The panel footer reports it (§9), because a menu must not be silently
    /// partial (S-6). The report is accurate in both directions: a source
    /// whose re-served batch fits withdraws its entry, so a menu that stops
    /// being partial stops saying it is.
    pub fn clipped(&self) -> bool {
        !self.clipped.is_empty()
    }

    /// Total stored candidates. For the matched count, use `ranked().len()`.
    pub fn total(&self) -> usize {
        self.items.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn labeled(label: &str) -> Candidate {
        Candidate {
            label: label.to_owned(),
            ..Candidate::default()
        }
    }

    fn ranked_labels(store: &CandidateStore) -> Vec<&str> {
        store
            .ranked()
            .iter()
            .map(|m| store.candidate(m.item).unwrap().label.as_str())
            .collect()
    }

    #[test]
    fn candidate_defaults_carry_no_extension_on_either_side() {
        let candidate = Candidate::default();
        assert_eq!((candidate.extend_left, candidate.extend_right), (0, 0));
        // Both ends survive the store round trip a session makes them take.
        let mut store = CandidateStore::new();
        store.push_batch([Candidate {
            label: "format".to_owned(),
            extend_left: 2,
            extend_right: 4,
            ..Candidate::default()
        }]);
        store.set_query("fo");
        let item = store.ranked()[0].item;
        let stored = store.candidate(item).unwrap();
        assert_eq!((stored.extend_left, stored.extend_right), (2, 4));
    }

    #[test]
    fn score_orders_before_everything_else() {
        let mut store = CandidateStore::new();
        // "spawn_local" only matches "spl" as a scatter; "split" matches it
        // as a prefix-adjacent run and must outrank it regardless of the
        // insertion order putting it second.
        store.push_batch([labeled("spawn_local"), labeled("split")]);
        store.set_query("spl");
        assert_eq!(ranked_labels(&store), ["split", "spawn_local"]);
    }

    #[test]
    fn nonmatching_candidates_drop_from_the_ranked_view() {
        let mut store = CandidateStore::new();
        store.push_batch([labeled("alpha"), labeled("beta")]);
        store.set_query("al");
        assert_eq!(ranked_labels(&store), ["alpha"]);
        store.set_query("zz");
        assert!(store.ranked().is_empty());
        assert_eq!(store.total(), 2);
    }

    #[test]
    fn priority_breaks_score_ties() {
        let mut store = CandidateStore::new();
        store.push_batch([
            labeled("prefix_one"),
            Candidate {
                label: "prefix_two".to_owned(),
                priority: 5,
                ..Candidate::default()
            },
        ]);
        store.set_query("prefix");
        assert_eq!(ranked_labels(&store), ["prefix_two", "prefix_one"]);
    }

    #[test]
    fn sort_text_breaks_priority_ties_and_falls_back_to_label() {
        let mut store = CandidateStore::new();
        store.push_batch([
            Candidate {
                label: "item_bb".to_owned(),
                ..Candidate::default()
            },
            Candidate {
                label: "item_aa".to_owned(),
                // sort_text overrides the label fallback: ranks *after*
                // item_bb despite the smaller label.
                sort_text: Some("zzz".to_owned()),
                ..Candidate::default()
            },
            Candidate {
                label: "item_cc".to_owned(),
                ..Candidate::default()
            },
        ]);
        store.set_query("item");
        assert_eq!(ranked_labels(&store), ["item_bb", "item_cc", "item_aa"]);
    }

    #[test]
    fn insertion_order_is_the_final_tiebreak() {
        let mut store = CandidateStore::new();
        // Identical rank inputs: arrival order (priority-ordered gather)
        // must hold.
        store.push_batch([
            Candidate {
                label: "same_b".to_owned(),
                sort_text: Some("s".to_owned()),
                ..Candidate::default()
            },
            Candidate {
                label: "same_a".to_owned(),
                sort_text: Some("s".to_owned()),
                ..Candidate::default()
            },
        ]);
        store.set_query("same");
        assert_eq!(ranked_labels(&store), ["same_b", "same_a"]);
    }

    #[test]
    fn empty_query_matches_everything_in_priority_order() {
        let mut store = CandidateStore::new();
        store.push_batch([
            labeled("bbb"),
            Candidate {
                label: "aaa".to_owned(),
                priority: 1,
                ..Candidate::default()
            },
        ]);
        assert_eq!(ranked_labels(&store), ["aaa", "bbb"]);
        assert_eq!(store.ranked()[0].score, 0);
    }

    #[test]
    fn filter_text_takes_precedence_over_the_label() {
        let mut store = CandidateStore::new();
        store.push_batch([
            Candidate {
                label: "…println!".to_owned(),
                filter_text: Some("println".to_owned()),
                ..Candidate::default()
            },
            labeled("print"),
        ]);
        // Matches through filter_text even though the label starts with a
        // char the query never mentions…
        store.set_query("pri");
        assert_eq!(ranked_labels(&store), ["print", "…println!"]);
        // …and a query matching the label but not the filter_text finds
        // nothing: filter_text *replaces* the label as the match target.
        store.set_query("…pr");
        assert!(store.ranked().is_empty());
    }

    #[test]
    fn match_positions_are_sorted_label_char_indices() {
        let mut store = CandidateStore::new();
        store.push_batch([labeled("foo_bar")]);
        store.set_query("fb");
        let item = store.ranked()[0].item;
        assert_eq!(store.match_positions(item), [0, 4]);
    }

    #[test]
    fn match_positions_are_char_not_byte_indices() {
        let mut store = CandidateStore::new();
        store.push_batch([labeled("héllo_wörld")]);
        store.set_query("hw");
        let item = store.ranked()[0].item;
        // 'w' is char 6; bytes would say 7 (é is two bytes).
        assert_eq!(store.match_positions(item), [0, 6]);
    }

    #[test]
    fn match_positions_empty_without_query_or_against_foreign_filter_text() {
        let mut store = CandidateStore::new();
        store.push_batch([
            labeled("plain"),
            Candidate {
                label: "shown".to_owned(),
                filter_text: Some("hidden".to_owned()),
                ..Candidate::default()
            },
        ]);
        assert_eq!(store.match_positions(0), Vec::<u32>::new());
        store.set_query("hid");
        let item = store.ranked()[0].item;
        assert_eq!(store.candidate(item).unwrap().label, "shown");
        // The match ran against "hidden"; positions into "shown" would be
        // wrong.
        assert_eq!(store.match_positions(item), Vec::<u32>::new());
    }

    #[test]
    fn smart_case_ignores_case_for_lowercase_queries_only() {
        let mut store = CandidateStore::new();
        store.push_batch([labeled("FooBar"), labeled("foobar")]);
        store.set_query("foob");
        assert_eq!(ranked_labels(&store).len(), 2);
        store.set_query("FooB");
        assert_eq!(ranked_labels(&store), ["FooBar"]);
    }

    #[test]
    fn batches_clip_at_the_cap() {
        let mut store = CandidateStore::new();
        store.push_batch((0..CANDIDATE_CAP + 5).map(|i| labeled(&format!("word_{i:05}"))));
        assert_eq!(store.total(), CANDIDATE_CAP);
        assert!(store.clipped());
        // A later batch still cannot enter.
        store.push_batch([labeled("late")]);
        assert_eq!(store.total(), CANDIDATE_CAP);
        store.set_query("word");
        assert_eq!(store.ranked().len(), CANDIDATE_CAP);
    }

    fn sourced(label: &str, source: &str, priority: i64) -> Candidate {
        Candidate {
            label: label.to_owned(),
            source: Some(source.to_owned()),
            priority,
            ..Candidate::default()
        }
    }

    #[test]
    fn a_high_priority_batch_evicts_low_priority_incumbents_at_the_cap() {
        let mut store = CandidateStore::new();
        // The case checked here: the synchronous word source fills the store
        // before the parked lsp gather returns.
        store.push_batch(
            (0..CANDIDATE_CAP).map(|i| sourced(&format!("word_{i:05}"), "buffer-word", 0)),
        );
        store.replace_batch("lsp", [sourced("wanted_completion", "lsp", 5)]);
        store.set_query("wanted");
        assert_eq!(ranked_labels(&store), ["wanted_completion"]);
        assert_eq!(store.total(), CANDIDATE_CAP);
        assert!(store.clipped());
    }

    #[test]
    fn equal_priority_arrivals_cannot_displace_incumbents() {
        let mut store = CandidateStore::new();
        store.push_batch((0..CANDIDATE_CAP).map(|i| sourced(&format!("first_{i:05}"), "a", 3)));
        store.push_batch([sourced("second", "b", 3)]);
        store.set_query("second");
        assert!(store.ranked().is_empty());
        assert!(store.clipped());
    }

    #[test]
    fn eviction_drops_the_lowest_priority_incumbents_first() {
        let mut store = CandidateStore::new();
        // Half the store at priority 3, half at 0, interleaved so the
        // choice cannot come out right by position.
        store.push_batch((0..CANDIDATE_CAP).map(|i| {
            let (source, priority) = if i.is_multiple_of(2) {
                ("mid", 3)
            } else {
                ("low", 0)
            };
            sourced(&format!("word_{i:05}"), source, priority)
        }));
        store.push_batch((0..4).map(|i| sourced(&format!("top_{i}"), "top", 5)));
        assert_eq!(store.total(), CANDIDATE_CAP);
        let survivors = |source: &str| {
            store
                .items
                .iter()
                .filter(|c| c.source.as_deref() == Some(source))
                .count()
        };
        assert_eq!(survivors("top"), 4);
        assert_eq!(survivors("mid"), CANDIDATE_CAP / 2);
        assert_eq!(survivors("low"), CANDIDATE_CAP / 2 - 4);
    }

    #[test]
    fn a_partial_high_priority_batch_takes_only_what_it_outranks() {
        let mut store = CandidateStore::new();
        // A full store holding two candidates the batch outranks and many
        // peers it does not.
        store.push_batch(
            (0..CANDIDATE_CAP - 2).map(|i| sourced(&format!("peer_{i:05}"), "peer", 5)),
        );
        store.push_batch([sourced("low_a", "low", 0), sourced("low_b", "low", 0)]);
        // Three candidates compete for the slots of the two incumbents the
        // batch outranks, so two of the three get in.
        store.push_batch([
            sourced("new_a", "new", 5),
            sourced("new_b", "new", 5),
            sourced("new_c", "new", 5),
        ]);
        assert_eq!(store.total(), CANDIDATE_CAP);
        store.set_query("new_");
        assert_eq!(ranked_labels(&store), ["new_a", "new_b"]);
        store.set_query("low_");
        assert!(store.ranked().is_empty());
        assert!(store.clipped());
    }

    #[test]
    fn replace_batch_frees_its_own_slots_before_readmitting() {
        let mut store = CandidateStore::new();
        store.push_batch((0..CANDIDATE_CAP).map(|i| sourced(&format!("old_{i:05}"), "lsp", 5)));
        assert!(!store.clipped());
        // A re-query at the same size fits exactly: this batch takes the
        // outgoing batch's slots, and nothing is evicted or dropped.
        store.replace_batch(
            "lsp",
            (0..CANDIDATE_CAP).map(|i| sourced(&format!("new_{i:05}"), "lsp", 5)),
        );
        assert_eq!(store.total(), CANDIDATE_CAP);
        assert!(!store.clipped());
        store.set_query("old_");
        assert!(store.ranked().is_empty());
    }

    #[test]
    fn clipped_reports_the_current_truth() {
        let mut store = CandidateStore::new();
        store
            .push_batch((0..CANDIDATE_CAP + 5).map(|i| sourced(&format!("word_{i:05}"), "lsp", 0)));
        assert!(store.clipped());
        // The isIncomplete re-query serves a batch that fits: the menu is
        // complete again and must stop reporting a clip.
        store.replace_batch("lsp", [sourced("narrowed", "lsp", 0)]);
        assert!(!store.clipped());
        // A clip a source reports for itself reads back the same way.
        store.mark_clipped(Some("lsp"));
        assert!(store.clipped());
        store.replace_batch("lsp", [sourced("narrowed", "lsp", 0)]);
        assert!(!store.clipped());
    }

    #[test]
    fn replace_batch_swaps_one_sources_candidates_and_keeps_the_rest() {
        let mut store = CandidateStore::new();
        store.push_batch([
            Candidate {
                label: "word_local".to_owned(),
                source: Some("buffer-word".to_owned()),
                ..Candidate::default()
            },
            Candidate {
                label: "word_first".to_owned(),
                source: Some("lsp".to_owned()),
                ..Candidate::default()
            },
        ]);
        store.set_query("word");
        // The isIncomplete re-query (CP-9): the lsp batch is replaced
        // wholesale. Appending would have kept "word_first" as a duplicate
        // peer.
        store.replace_batch(
            "lsp",
            [Candidate {
                label: "word_second".to_owned(),
                source: Some("lsp".to_owned()),
                ..Candidate::default()
            }],
        );
        assert_eq!(ranked_labels(&store), ["word_local", "word_second"]);
        assert_eq!(store.total(), 2);
    }

    #[test]
    fn push_after_query_ranks_the_new_batch_against_the_current_prefix() {
        let mut store = CandidateStore::new();
        store.push_batch([labeled("alpha")]);
        store.set_query("al");
        // The CS-3 case: a parked source's batch arrives after typing moved
        // the prefix, and it must be filtered against the *current* one
        // (CP-3). The scores are equal, so the label-fallback sort key orders
        // the pair.
        store.push_batch([labeled("almond"), labeled("beta")]);
        assert_eq!(ranked_labels(&store), ["almond", "alpha"]);
    }

    // ── The buffer-word scan ─────────────────────────────────────────

    fn words(text: &str) -> Vec<String> {
        collect_words(text, 3, None, WORD_CANDIDATE_LIMIT).0
    }

    #[test]
    fn the_scan_keeps_buffer_order_and_dedupes() {
        assert_eq!(
            words("zebra apple zebra melon apple"),
            ["zebra", "apple", "melon"]
        );
    }

    #[test]
    fn the_scan_splits_on_the_word_class_and_skips_short_words() {
        // Punctuation, digits inside a word, and words under the three-byte
        // minimum.
        assert_eq!(
            words("fn main() { let x = to_owned(y2); }"),
            ["main", "let", "to_owned"]
        );
    }

    #[test]
    fn the_scan_excludes_the_word_being_typed() {
        let (found, clipped) = collect_words("render rendering render", 3, Some("render"), 100);
        assert_eq!(found, ["rendering"]);
        assert!(!clipped);
    }

    #[test]
    fn the_scan_stops_at_the_limit_and_reports_the_loss() {
        let (found, clipped) = collect_words("alpha bravo charlie delta", 3, None, 2);
        assert_eq!(found, ["alpha", "bravo"]);
        assert!(clipped, "two more words were there to serve");
    }

    #[test]
    fn a_scan_that_ends_on_the_limit_is_not_clipped() {
        // Exactly `limit` distinct words, then only repeats: nothing was
        // lost, so the footer must not report a clip.
        let (found, clipped) = collect_words("alpha bravo alpha bravo", 3, None, 2);
        assert_eq!(found, ["alpha", "bravo"]);
        assert!(!clipped);
    }

    #[test]
    fn the_scan_and_the_anchor_share_one_word_class() {
        // The anchor takes "naïve" whole, so the scan must offer it whole: a
        // narrower scan class would offer fragments no typed prefix could
        // match.
        assert!(is_word_char('ï'));
        assert_eq!(words("naïve resume"), ["naïve", "resume"]);
        assert_eq!(words("日本語 x"), ["日本語"]);
    }

    #[test]
    fn a_cancelled_scan_returns_nothing() {
        let text: String = (0..4_000)
            .map(|i| format!("word{i:05} "))
            .collect::<String>();
        assert!(
            collect_words_cancellable(&text, 3, None, WORD_CANDIDATE_LIMIT, || true).is_none(),
            "the token is checked inside the scan, not only before it"
        );
        // The same scan with a token that never fires runs to completion.
        let (found, _) = collect_words(&text, 3, None, WORD_CANDIDATE_LIMIT);
        assert_eq!(found.len(), 4_000);
    }
}
