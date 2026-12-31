//! The AccessKit tree source (GC-5, GU-9/GU-13): a pure builder from the
//! client read model — visible cached lines, cursor, chrome — to a full
//! `TreeUpdate`. The tree exposes the viewport, not the document (GU-13):
//! one text container per layout window, one text run per visible row,
//! the primary caret as a degenerate text selection.
//!
//! Everything here is data-in/data-out so the tree logic unit-tests without
//! a font system or a window; `lib.rs` assembles the inputs from the client
//! cache and the shaped layouts (the same buffers paint uses, which extends
//! GU-7's one-layout invariant to the AT) and only inside `update_if_active`,
//! so a session with no assistive technology does none of this work.

use accesskit::{
    Live, Node, NodeId, Rect, Role, TextDirection, TextPosition, TextSelection, Tree, TreeId,
    TreeUpdate,
};

/// Runs are chunked where a wrapped line goes on in the next row, and at 255
/// characters because `character_lengths` and `word_starts` are `u8` slices
/// (egui's `MAX_CHARS_PER_TEXT_RUN` has the same constraint).
const MAX_RUN_CHARS: usize = 255;

/// Window key for the pre-layout fallback window (`WinRect.id` = `None`).
/// Collides only if the server ever allocates 4095 real windows (ids are
/// small and sequential); accepted.
pub(crate) const FALLBACK_WIN: u64 = 0xFFF;

const ROOT: NodeId = NodeId(1);
const STATUS: NodeId = NodeId(2);
const PROMPT_DIALOG: NodeId = NodeId(3);
const PROMPT_INPUT: NodeId = NodeId(4);

/// Node ids are pure functions of stable identity — (window, line, chunk) —
/// so a line keeps its node across scrolls and full-tree pushes and the AT
/// tracks it instead of re-announcing. Packing: tag ≪ 60 | win ≪ 48 (12
/// bits) | line ≪ 8 (40 bits) | chunk (8 bits). A 40-bit line index covers
/// a trillion lines; overflow wraps into id collision, accepted.
fn doc_id(win: u64) -> NodeId {
    NodeId((1 << 60) | (win & 0xFFF))
}

fn run_id(win: u64, line: u64, chunk: usize) -> NodeId {
    NodeId(
        (2 << 60) | ((win & 0xFFF) << 48) | ((line & 0xFF_FFFF_FFFF) << 8) | (chunk as u64 & 0xFF),
    )
}

fn prompt_run_id(chunk: usize) -> NodeId {
    NodeId((3 << 60) | (chunk as u64 & 0xFF))
}

fn panel_id(win: u64) -> NodeId {
    NodeId((4 << 60) | (win & 0xFFF))
}

fn option_id(win: u64, row: usize) -> NodeId {
    NodeId((5 << 60) | ((win & 0xFFF) << 48) | (row as u64 & 0xFFFF_FFFF_FFFF))
}

/// One layout window's contribution to the tree.
pub(crate) struct AccessWin {
    /// Layout window id, or [`FALLBACK_WIN`] pre-layout.
    pub key: u64,
    /// The window's label, the one its status row shows in a split.
    pub label: String,
    /// Text rect in physical px: x, y, w, text height (status row excluded).
    pub rect: (f32, f32, f32, f32),
    /// The window's horizontal scroll in physical px (DP-16): line geometry
    /// is line-origin-relative, and the origin sits that far left of the
    /// rect's edge.
    pub left_px: f32,
    pub focused: bool,
    /// The primary cursor as (line, char column), set only for the focused
    /// window. The caret becomes the container's degenerate selection when its
    /// row is among those of `lines` in sight, and is silently dropped while
    /// scrolled out of the cached viewport.
    pub cursor: Option<(u64, u64)>,
    pub lines: Vec<AccessLine>,
    /// The floating panel shown over the window's text.
    pub panel: Option<AccessPanel>,
}

/// A floating panel (docs/display.org DV-11), one string per row. It never
/// owns focus: the keys that move its selection go to the text.
pub(crate) struct AccessPanel {
    /// The box its rows are in, in physical px: x, y, width and height. It can
    /// be too low for all of them.
    pub rect: [f32; 4],
    pub rows: Vec<String>,
    pub selected: Option<usize>,
}

/// One visible line: its settled-grid position (animation offsets are
/// presentation and never reach the AT) and per-character geometry from the
/// shaped layout.
pub(crate) struct AccessLine {
    pub line: u64,
    /// Top y of its first row in physical px (absolute, settled).
    pub y: f32,
    /// The line text, no trailing newline (the builder appends one, per the
    /// AccessKit hard-break contract).
    pub text: String,
    /// Per character (Unicode scalar, the wire's char-column unit): (row, x,
    /// advance) relative to the line origin.
    pub chars: Vec<(usize, f32, f32)>,
}

/// The live prompt overlay (GU-12): a modal dialog that takes tree focus just
/// as it takes the keyboard.
pub(crate) struct AccessPrompt {
    pub message: String,
    pub text: String,
    /// Caret as a char index into `text`.
    pub cursor: usize,
    /// Per character (row, x, advance) relative to the input origin; the input
    /// is one row.
    pub chars: Vec<(usize, f32, f32)>,
}

/// One ≤255-character slice of a line's character stream, ready to become a
/// `TextRun` node.
struct RunChunk {
    /// Which chunk of its line this is.
    index: usize,
    /// The row it is on.
    row: usize,
    /// The first character's index in the line.
    start: usize,
    value: String,
    lengths: Vec<u8>,
    positions: Vec<f32>,
    widths: Vec<f32>,
    word_starts: Vec<u8>,
    /// Pixel extent relative to the line origin.
    x0: f32,
    x1: f32,
}

/// Chunk a line's character stream. With `hard_break` the stream gains a
/// trailing `\n` counted as one character at the line's end x with zero
/// width (the Notepad convention: selecting it highlights nothing). Always
/// yields at least one (possibly empty) chunk so a caret has a node to sit
/// in.
fn chunk_line(text: &str, chars: &[(usize, f32, f32)], hard_break: bool) -> Vec<RunChunk> {
    let end = chars
        .last()
        .map_or((0, 0.0, 0.0), |&(row, x, w)| (row, x + w, 0.0));
    let stream = text
        .chars()
        .enumerate()
        .map(|(i, ch)| (ch, chars.get(i).copied().unwrap_or(end)))
        .chain(hard_break.then_some(('\n', end)));
    let chunk_at = |index, row, start, x| RunChunk {
        index,
        row,
        start,
        value: String::new(),
        lengths: Vec::new(),
        positions: Vec::new(),
        widths: Vec::new(),
        word_starts: Vec::new(),
        x0: x,
        x1: x,
    };
    let mut chunks: Vec<RunChunk> = Vec::new();
    let mut prev_ws = true;
    for (i, (ch, (row, x, w))) in stream.enumerate() {
        if chunks
            .last()
            .is_none_or(|chunk| chunk.row != row || chunk.lengths.len() == MAX_RUN_CHARS)
        {
            chunks.push(chunk_at(chunks.len(), row, i, x));
        }
        // A chunk always exists here because of the push above.
        let Some(chunk) = chunks.last_mut() else {
            continue;
        };
        if !ch.is_whitespace() && prev_ws {
            chunk.word_starts.push(chunk.lengths.len() as u8);
        }
        prev_ws = ch.is_whitespace();
        chunk.value.push(ch);
        chunk.lengths.push(ch.len_utf8() as u8);
        chunk.positions.push(x - chunk.x0);
        chunk.widths.push(w);
        chunk.x1 = chunk.x1.max(x + w);
    }
    if chunks.is_empty() {
        chunks.push(chunk_at(0, 0, 0, 0.0));
    }
    chunks
}

/// Map a caret at character `col` of a line to its (chunk, index). The index is
/// the chunk's length only for a caret at the end of a stream without a hard
/// break: a document line's trailing `\n` keeps the caret strictly inside.
fn caret_in_chunks(chunks: &[RunChunk], col: usize) -> (usize, usize) {
    let at = chunks.partition_point(|chunk| chunk.start <= col);
    let chunk = at.saturating_sub(1);
    let start = chunks.get(chunk).map_or(0, |chunk| chunk.start);
    (chunk, col - start)
}

fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
    Rect {
        x0: f64::from(x0),
        y0: f64::from(y0),
        x1: f64::from(x1),
        y1: f64::from(y1),
    }
}

/// Emit `chunks` as `TextRun` nodes with ids from `id_of`, each linked to its
/// neighbors on the same row, pushing onto `nodes` and returning the ids. `y` is
/// the top of row 0.
fn push_runs(
    nodes: &mut Vec<(NodeId, Node)>,
    chunks: Vec<RunChunk>,
    y: f32,
    line_h: f32,
    x_off: f32,
    id_of: impl Fn(usize) -> NodeId,
) -> Vec<NodeId> {
    let ids: Vec<NodeId> = chunks.iter().map(|chunk| id_of(chunk.index)).collect();
    let rows: Vec<usize> = chunks.iter().map(|chunk| chunk.row).collect();
    for (c, chunk) in chunks.into_iter().enumerate() {
        let y = y + chunk.row as f32 * line_h;
        let mut node = Node::new(Role::TextRun);
        node.set_bounds(rect(x_off + chunk.x0, y, x_off + chunk.x1, y + line_h));
        node.set_text_direction(TextDirection::LeftToRight);
        node.set_value(chunk.value);
        node.set_character_lengths(chunk.lengths);
        node.set_character_positions(chunk.positions);
        node.set_character_widths(chunk.widths);
        node.set_word_starts(chunk.word_starts);
        if c > 0 && rows[c - 1] == rows[c] {
            node.set_previous_on_line(ids[c - 1]);
        }
        if rows.get(c + 1) == Some(&rows[c]) {
            node.set_next_on_line(ids[c + 1]);
        }
        nodes.push((ids[c], node));
    }
    ids
}

/// Build the full tree (the proxy-constructed adapter requires every update
/// to be a full tree). Focus routing mirrors input routing: a live prompt gets
/// it, else the layout-focused window's container, else the root.
pub(crate) fn build_tree(
    wins: &[AccessWin],
    status: &str,
    prompt: Option<&AccessPrompt>,
    line_h: f32,
) -> TreeUpdate {
    let mut nodes: Vec<(NodeId, Node)> = Vec::new();
    let mut root_children: Vec<NodeId> = Vec::new();
    let mut focus = ROOT;

    for win in wins {
        let (wx, wy, ww, wh) = win.rect;
        let mut doc = Node::new(Role::MultilineTextInput);
        doc.set_label(win.label.as_str());
        doc.set_bounds(rect(wx, wy, wx + ww, wy + wh));
        let mut children: Vec<NodeId> = Vec::new();
        for line in &win.lines {
            let mut chunks = chunk_line(&line.text, &line.chars, true);
            let caret = win
                .cursor
                .filter(|(at, _)| *at == line.line)
                .map(|(_, col)| {
                    // Clamp to the text (the caret never passes the newline).
                    let end = line.text.chars().count();
                    caret_in_chunks(
                        &chunks,
                        usize::try_from(col).map_or(end, |col| col.min(end)),
                    )
                });
            // A line that wraps can go on outside the window.
            let whole = wy - 0.5..=wy + wh - line_h + 0.5;
            chunks.retain(|chunk| whole.contains(&(line.y + chunk.row as f32 * line_h)));
            if let Some((chunk, index)) = caret
                && chunks.iter().any(|shown| shown.index == chunk)
            {
                let position = TextPosition {
                    node: run_id(win.key, line.line, chunk),
                    character_index: index,
                };
                doc.set_text_selection(TextSelection {
                    anchor: position,
                    focus: position,
                });
            }
            children.extend(push_runs(
                &mut nodes,
                chunks,
                line.y,
                line_h,
                wx - win.left_px,
                |c| run_id(win.key, line.line, c),
            ));
        }
        doc.set_children(children);
        let id = doc_id(win.key);
        nodes.push((id, doc));
        root_children.push(id);
        if win.focused {
            focus = id;
        }
        if let Some(panel) = &win.panel {
            let [x, y, w, h] = panel.rect;
            let mut options: Vec<NodeId> = Vec::with_capacity(panel.rows.len());
            for (row, text) in panel.rows.iter().enumerate() {
                let mut option = Node::new(Role::ListBoxOption);
                option.set_label(text.as_str());
                option.set_selected(panel.selected == Some(row));
                let top = row as f32 * line_h;
                if top + line_h <= h + 0.5 {
                    option.set_bounds(rect(x, y + top, x + w, y + top + line_h));
                }
                options.push(option_id(win.key, row));
                nodes.push((option_id(win.key, row), option));
            }
            let mut list = Node::new(Role::ListBox);
            list.set_label(format!("Panel over {}", win.label));
            list.set_bounds(rect(x, y, x + w, y + h));
            list.set_children(options);
            nodes.push((panel_id(win.key), list));
            root_children.push(panel_id(win.key));
        }
    }

    let mut status_node = Node::new(Role::Label);
    // A Label's accessible name resolves from `value`, not `label`
    // (`label_comes_from_value` upstream; `label` on other roles means
    // "labelled by this string").
    status_node.set_value(status);
    status_node.set_live(Live::Polite);
    nodes.push((STATUS, status_node));
    root_children.push(STATUS);

    if let Some(prompt) = prompt {
        let chunks = chunk_line(&prompt.text, &prompt.chars, false);
        let end = prompt.text.chars().count();
        let (chunk, index) = caret_in_chunks(&chunks, prompt.cursor.min(end));
        let run_ids = push_runs(&mut nodes, chunks, 0.0, line_h, 0.0, prompt_run_id);
        let mut input = Node::new(Role::TextInput);
        let position = TextPosition {
            node: run_ids[chunk.min(run_ids.len() - 1)],
            character_index: index,
        };
        input.set_text_selection(TextSelection {
            anchor: position,
            focus: position,
        });
        input.set_children(run_ids);
        nodes.push((PROMPT_INPUT, input));
        let mut dialog = Node::new(Role::Dialog);
        dialog.set_label(prompt.message.as_str());
        dialog.set_modal();
        dialog.set_children(vec![PROMPT_INPUT]);
        nodes.push((PROMPT_DIALOG, dialog));
        root_children.push(PROMPT_DIALOG);
        focus = PROMPT_INPUT;
    }

    let mut root = Node::new(Role::Window);
    root.set_label("iota");
    root.set_children(root_children);
    nodes.push((ROOT, root));

    let mut tree = Tree::new(ROOT);
    tree.toolkit_name = Some("iota".to_owned());
    TreeUpdate {
        nodes,
        tree: Some(tree),
        tree_id: TreeId::ROOT,
        focus,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// Synthetic monospace geometry: 10 px per char.
    fn mono_chars(text: &str) -> Vec<(usize, f32, f32)> {
        (0..text.chars().count())
            .map(|i| (0, i as f32 * 10.0, 10.0))
            .collect()
    }

    fn win(lines: Vec<AccessLine>, cursor: Option<(u64, u64)>) -> AccessWin {
        AccessWin {
            key: 7,
            label: "alpha.txt".into(),
            rect: (0.0, 0.0, 800.0, 400.0),
            left_px: 0.0,
            focused: true,
            cursor,
            lines,
            panel: None,
        }
    }

    fn line(n: u64, text: &str) -> AccessLine {
        AccessLine {
            line: n,
            y: n as f32 * 20.0,
            text: text.to_owned(),
            chars: mono_chars(text),
        }
    }

    fn node_of(update: &TreeUpdate, id: NodeId) -> &Node {
        &update.nodes.iter().find(|(nid, _)| *nid == id).unwrap().1
    }

    #[test]
    fn runs_carry_the_hard_break_and_consistent_slices() {
        let update = build_tree(&[win(vec![line(0, "hi there")], None)], "", None, 20.0);
        let run = node_of(&update, run_id(7, 0, 0));
        assert_eq!(run.value(), Some("hi there\n"));
        // Slice lengths agree and the byte sum equals the value length.
        let lengths = run.character_lengths();
        assert_eq!(lengths.len(), 9);
        assert_eq!(lengths.iter().map(|&l| usize::from(l)).sum::<usize>(), 9);
        assert_eq!(run.character_positions().unwrap().len(), 9);
        assert_eq!(run.character_widths().unwrap().len(), 9);
        // The newline sits at the line's end x with zero width.
        assert_eq!(run.character_positions().unwrap()[8], 80.0);
        assert_eq!(run.character_widths().unwrap()[8], 0.0);
        // Words start at "hi" and "there".
        assert_eq!(run.word_starts(), &[0, 3]);
    }

    #[test]
    fn empty_line_is_a_lone_newline_run() {
        let update = build_tree(&[win(vec![line(3, "")], None)], "", None, 20.0);
        let run = node_of(&update, run_id(7, 3, 0));
        assert_eq!(run.value(), Some("\n"));
        assert_eq!(run.character_lengths(), &[1]);
    }

    #[test]
    fn long_lines_chunk_at_255_and_link() {
        let text: String = "x".repeat(255);
        let update = build_tree(&[win(vec![line(0, &text)], None)], "", None, 20.0);
        // 255 chars + newline = 256-char stream = two chunks.
        let first = node_of(&update, run_id(7, 0, 0));
        let second = node_of(&update, run_id(7, 0, 1));
        assert_eq!(first.character_lengths().len(), 255);
        assert_eq!(second.value(), Some("\n"));
        assert_eq!(first.next_on_line(), Some(run_id(7, 0, 1)));
        assert_eq!(second.previous_on_line(), Some(run_id(7, 0, 0)));
        // The document's children hold both, in order.
        let doc = node_of(&update, doc_id(7));
        assert_eq!(doc.children(), &[run_id(7, 0, 0), run_id(7, 0, 1)]);
    }

    /// A line of `text` in rows of `columns`, from the first one at `y`.
    fn wrapped(n: u64, y: f32, text: &str, columns: usize) -> AccessLine {
        let at = |i| (i / columns, (i % columns) as f32 * 10.0, 10.0);
        AccessLine {
            line: n,
            y,
            text: text.to_owned(),
            chars: (0..text.chars().count()).map(at).collect(),
        }
    }

    #[test]
    fn a_wrapped_line_is_a_run_on_each_row() {
        let lines = vec![wrapped(4, 40.0, "one two three", 4), line(5, "next")];
        let update = build_tree(&[win(lines, Some((4, 8)))], "", None, 20.0);
        let doc = node_of(&update, doc_id(7));
        let runs: Vec<&Node> = doc
            .children()
            .iter()
            .map(|&id| node_of(&update, id))
            .collect();
        let text: Vec<_> = runs.iter().map(|run| run.value().unwrap()).collect();
        assert_eq!(text, ["one ", "two ", "thre", "e\n", "next\n"]);
        for (row, (run, width)) in runs.iter().zip([40.0, 40.0, 40.0, 10.0]).enumerate() {
            let y = 40.0 + row as f64 * 20.0;
            let bounds = run.bounds().unwrap();
            assert_eq!((bounds.x0, bounds.x1), (0.0, width), "row {row}");
            assert_eq!((bounds.y0, bounds.y1), (y, y + 20.0), "row {row}");
            assert_eq!(run.character_positions().unwrap()[0], 0.0);
            // A row ends the line for a reader that goes up and down.
            assert_eq!((run.previous_on_line(), run.next_on_line()), (None, None));
        }
        assert_eq!(runs[1].word_starts(), &[0]);
        assert!(runs[3].word_starts().is_empty(), "the end of a word");
        // The caret on the first character of the third row.
        let caret = doc.text_selection().unwrap().focus;
        assert_eq!((caret.node, caret.character_index), (run_id(7, 4, 2), 0));
    }

    #[test]
    fn a_wrapped_lines_rows_outside_the_window_are_not_in_the_tree() {
        let text = "x".repeat(1_000);
        let shown = |column| {
            // Twenty rows of a hundred, the first of them the thirtieth.
            let lines = vec![wrapped(0, -600.0, &text, 10)];
            build_tree(&[win(lines, Some((0, column)))], "", None, 20.0)
        };
        let update = shown(305);
        let doc = node_of(&update, doc_id(7));
        let expected: Vec<NodeId> = (30..50).map(|row| run_id(7, 0, row)).collect();
        assert_eq!(doc.children(), expected);
        let caret = doc.text_selection().unwrap().focus;
        assert_eq!((caret.node, caret.character_index), (run_id(7, 0, 30), 5));
        for outside in [299, 500, 1_000] {
            let update = shown(outside);
            assert!(node_of(&update, doc_id(7)).text_selection().is_none());
        }
    }

    #[test]
    fn a_wrapped_row_of_more_than_255_characters_links_its_runs() {
        let lines = vec![wrapped(0, 0.0, &"x".repeat(400), 300)];
        let update = build_tree(&[win(lines, Some((0, 300)))], "", None, 20.0);
        let run = |chunk| node_of(&update, run_id(7, 0, chunk));
        let lengths = [0, 1, 2].map(|chunk| run(chunk).character_lengths().len());
        assert_eq!(lengths, [255, 45, 101]);
        assert_eq!(run(0).next_on_line(), Some(run_id(7, 0, 1)));
        assert_eq!(run(1).previous_on_line(), Some(run_id(7, 0, 0)));
        assert_eq!(run(1).next_on_line(), None);
        assert_eq!(run(2).previous_on_line(), None);
        let caret = node_of(&update, doc_id(7)).text_selection().unwrap().focus;
        assert_eq!((caret.node, caret.character_index), (run_id(7, 0, 2), 0));
    }

    #[test]
    fn caret_maps_into_the_owning_chunk() {
        let text: String = "y".repeat(300);
        let update = build_tree(&[win(vec![line(5, &text)], Some((5, 260)))], "", None, 20.0);
        let doc = node_of(&update, doc_id(7));
        let sel = doc.text_selection().unwrap();
        assert_eq!(sel.focus.node, run_id(7, 5, 1));
        assert_eq!(sel.focus.character_index, 5);
        assert_eq!(sel.anchor, sel.focus);
    }

    #[test]
    fn caret_at_line_end_sits_on_the_newline() {
        let update = build_tree(&[win(vec![line(0, "abc")], Some((0, 3)))], "", None, 20.0);
        let sel = node_of(&update, doc_id(7)).text_selection().unwrap();
        // Index 3 is the \n item: on the break, not after it (the
        // AccessKit hard-break contract).
        assert_eq!(sel.focus.node, run_id(7, 0, 0));
        assert_eq!(sel.focus.character_index, 3);
    }

    #[test]
    fn caret_at_end_of_chunk_sized_line_lands_on_the_newline_chunk() {
        let text: String = "w".repeat(255);
        let update = build_tree(&[win(vec![line(0, &text)], Some((0, 255)))], "", None, 20.0);
        let sel = node_of(&update, doc_id(7)).text_selection().unwrap();
        // Not (chunk 0, index 255): the newline got its own chunk, and the
        // end-of-line caret belongs on the break itself.
        assert_eq!(sel.focus.node, run_id(7, 0, 1));
        assert_eq!(sel.focus.character_index, 0);
    }

    #[test]
    fn caret_off_viewport_drops_the_selection() {
        let update = build_tree(&[win(vec![line(0, "abc")], Some((99, 0)))], "", None, 20.0);
        assert!(node_of(&update, doc_id(7)).text_selection().is_none());
        // Focus still lands on the focused window's container.
        assert_eq!(update.focus, doc_id(7));
    }

    #[test]
    fn prompt_owns_focus_and_caret() {
        let prompt = AccessPrompt {
            message: "Find file:".into(),
            text: "src/ma".into(),
            cursor: 6,
            chars: mono_chars("src/ma"),
        };
        let update = build_tree(
            &[win(vec![line(0, "doc")], Some((0, 0)))],
            "status",
            Some(&prompt),
            20.0,
        );
        assert_eq!(update.focus, PROMPT_INPUT);
        let input = node_of(&update, PROMPT_INPUT);
        let sel = input.text_selection().unwrap();
        assert_eq!(sel.focus.node, prompt_run_id(0));
        // No hard break in a single-line input: end-of-text caret is index
        // == slice length, which is allowed at end of line.
        assert_eq!(sel.focus.character_index, 6);
        let dialog = node_of(&update, PROMPT_DIALOG);
        assert_eq!(dialog.label(), Some("Find file:"));
        assert!(dialog.is_modal());
    }

    #[test]
    fn empty_prompt_still_has_a_run_for_the_caret() {
        let prompt = AccessPrompt {
            message: "Command:".into(),
            text: String::new(),
            cursor: 0,
            chars: Vec::new(),
        };
        let update = build_tree(&[], "", Some(&prompt), 20.0);
        let sel = node_of(&update, PROMPT_INPUT).text_selection().unwrap();
        assert_eq!(sel.focus.node, prompt_run_id(0));
        assert_eq!(sel.focus.character_index, 0);
        assert_eq!(node_of(&update, prompt_run_id(0)).value(), Some(""));
    }

    #[test]
    fn ids_are_stable_and_distinct_across_windows() {
        assert_eq!(run_id(1, 40, 0), run_id(1, 40, 0));
        assert_ne!(run_id(1, 40, 0), run_id(2, 40, 0));
        assert_ne!(run_id(1, 40, 0), run_id(1, 41, 0));
        assert_ne!(run_id(1, 40, 0), run_id(1, 40, 1));
        assert_ne!(doc_id(1), doc_id(2));
        assert_ne!(doc_id(FALLBACK_WIN), ROOT);
        assert_ne!(panel_id(1), panel_id(2));
        assert_ne!(option_id(1, 0), option_id(2, 0));
        assert_ne!(option_id(1, 0), option_id(1, 1));
    }

    #[test]
    fn a_panel_is_a_list_with_its_selected_row() {
        let without = win(vec![line(0, "sa")], Some((0, 2)));
        let update = build_tree(&[without], "", None, 20.0);
        assert!(
            update
                .nodes
                .iter()
                .all(|(_, node)| node.role() != Role::ListBox)
        );

        let mut with = win(vec![line(0, "sa")], Some((0, 2)));
        with.panel = Some(AccessPanel {
            rect: [30.0, 40.0, 60.0, 40.0],
            rows: vec!["save".into(), "say".into(), "sail".into()],
            selected: Some(1),
        });
        let update = build_tree(&[with], "", None, 20.0);
        let list = node_of(&update, panel_id(7));
        assert_eq!(list.role(), Role::ListBox);
        assert_eq!(list.label(), Some("Panel over alpha.txt"));
        assert_eq!(list.bounds(), Some(rect(30.0, 40.0, 90.0, 80.0)));
        let options: Vec<_> = list
            .children()
            .iter()
            .map(|&id| node_of(&update, id))
            .map(|node| {
                assert_eq!(node.role(), Role::ListBoxOption);
                (node.label(), node.is_selected(), node.bounds())
            })
            .collect();
        let first = rect(30.0, 40.0, 90.0, 60.0);
        let second = rect(30.0, 60.0, 90.0, 80.0);
        assert_eq!(
            options,
            [
                (Some("save"), Some(false), Some(first)),
                (Some("say"), Some(true), Some(second)),
                // There is no room for it on the screen.
                (Some("sail"), Some(false), None),
            ]
        );
        let root = node_of(&update, ROOT);
        assert_eq!(root.children(), &[doc_id(7), panel_id(7), STATUS]);
        // Keys still go to the text.
        assert_eq!(update.focus, doc_id(7));
    }

    #[test]
    fn no_views_yields_root_focus_and_a_live_status() {
        let update = build_tree(&[], "-- INSERT --", None, 20.0);
        assert_eq!(update.focus, ROOT);
        let status = node_of(&update, STATUS);
        assert_eq!(status.value(), Some("-- INSERT --"));
        assert_eq!(status.live(), Some(Live::Polite));
        let root = node_of(&update, ROOT);
        assert_eq!(root.children(), &[STATUS]);
    }

    #[test]
    fn multiple_of_255_prompt_caret_lands_at_last_chunk_end() {
        let text: String = "z".repeat(255);
        let prompt = AccessPrompt {
            message: "m".into(),
            text: text.clone(),
            cursor: 255,
            chars: mono_chars(&text),
        };
        let update = build_tree(&[], "", Some(&prompt), 20.0);
        let sel = node_of(&update, PROMPT_INPUT).text_selection().unwrap();
        assert_eq!(sel.focus.node, prompt_run_id(0));
        assert_eq!(sel.focus.character_index, 255);
    }
}
