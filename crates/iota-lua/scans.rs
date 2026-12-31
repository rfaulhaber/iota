//! Text scans and counted loops driven from Lua: a count the text cannot
//! satisfy stops at the edge, and the scans the packages hand to Rust agree
//! with a step-by-step walk over the same text.

use std::time::{Duration, Instant};

use iota_core::editor::Editor;
use iota_core::view::ViewId;

use crate::buffer::BufferHandle;
use crate::command::Dispatcher;
use crate::keymap::InputRouter;
use crate::runtime::LuaRuntime;
use crate::test_support::{key, set_state, setup, setup_emacs, view_text};
use crate::view::ViewHandle;

/// A vim normal-mode view on `text`, its caret at byte `at`.
fn vim_on(text: &str, at: usize) -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    let (rt, d, r, v) = setup();
    {
        let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
        let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
        buffer.insert(0, text).unwrap();
        buffer.clear_undo_history();
        view.primary().move_to(buffer, at).unwrap();
    }
    set_state(&rt, v, "normal");
    (rt, d, r, v)
}

fn feed(rt: &LuaRuntime, d: &mut Dispatcher, r: &mut InputRouter, v: ViewId, tokens: &[&str]) {
    for token in tokens {
        key(r, rt, d, v, token);
    }
}

/// Ten digits, past what a count can hold.
const HUGE: [&str; 10] = ["9"; 10];

fn head(rt: &LuaRuntime, v: ViewId) -> usize {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(v).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    view.primary().head_offset(buffer).unwrap()
}

/// Every counted key ends where a count that just exhausts the text ends, and
/// does so at once: a loop that ran the count out would take minutes.
#[tokio::test]
async fn a_count_past_the_text_stops_at_its_edge() {
    let text = "one two three\n\nfour (five) six\n".repeat(4);
    let keys: [&[&str]; 24] = [
        &["h"],
        &["l"],
        &["j"],
        &["k"],
        &["w"],
        &["b"],
        &["e"],
        &["W"],
        &["B"],
        &["E"],
        &["{"],
        &["}"],
        &[" "],
        &["<bs>"],
        &["C-f"],
        &["C-b"],
        &["x"],
        &["X"],
        &["~"],
        &["J"],
        &["d", "w"],
        &["d", "}"],
        &["C-v", "l", "d"],
        &["v", "w", "d"],
    ];
    for tokens in keys {
        let run = |count: &[&str]| {
            let (rt, mut d, mut r, v) = vim_on(&text, 50);
            // The count goes to the motion, where there is one.
            let (before, last) = match tokens {
                ["C-v", "l", "d"] => (&tokens[..1], &tokens[1..]),
                ["v", "w", "d"] => (&tokens[..1], &tokens[1..]),
                _ => (&tokens[..0], tokens),
            };
            feed(&rt, &mut d, &mut r, v, before);
            feed(&rt, &mut d, &mut r, v, count);
            let start = Instant::now();
            feed(&rt, &mut d, &mut r, v, last);
            assert!(start.elapsed() < Duration::from_secs(5), "{tokens:?}");
            (view_text(&rt, v), head(&rt, v))
        };
        assert_eq!(run(&HUGE), run(&["9", "9", "9"]), "{tokens:?}");
    }
}

#[tokio::test]
async fn a_count_past_the_history_undoes_what_there_is() {
    let (rt, mut d, mut r, v) = vim_on("abcdef", 0);
    feed(&rt, &mut d, &mut r, v, &["x", "x", "x"]);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &HUGE);
    feed(&rt, &mut d, &mut r, v, &["u"]);
    assert_eq!(view_text(&rt, v), "abcdef");
    feed(&rt, &mut d, &mut r, v, &HUGE);
    feed(&rt, &mut d, &mut r, v, &["C-r"]);
    assert_eq!(view_text(&rt, v), "def");
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// The emacs argument gathers its own digits, so it has its own limit, and the
/// package's loops have their own ends.
#[tokio::test]
async fn an_emacs_argument_past_the_text_stops_at_its_edge() {
    let text = "one two three\n\nfour (five) six\n".repeat(4);
    let keys = [
        "C-f", "C-b", "C-n", "C-p", "M-f", "M-b", "M-{", "M-}", "C-v", "M-v", "C-d", "<bs>", "C-k",
        "M-d", "M-<bs>", "M-u",
    ];
    for token in keys {
        let run = |digits: &[&str]| {
            let (rt, mut d, mut r, v) = setup_emacs();
            {
                let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
                let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
                buffer.insert(0, &text).unwrap();
                view.primary().move_to(buffer, 50).unwrap();
            }
            feed(&rt, &mut d, &mut r, v, &["C-u"]);
            feed(&rt, &mut d, &mut r, v, digits);
            let start = Instant::now();
            feed(&rt, &mut d, &mut r, v, &[token]);
            assert!(start.elapsed() < Duration::from_secs(5), "{token}");
            (view_text(&rt, v), head(&rt, v))
        };
        assert_eq!(run(&HUGE), run(&["9", "9", "9"]), "{token}");
    }
}

#[tokio::test]
async fn an_emacs_argument_does_not_insert_text_without_end() {
    for (token, small) in [("x", "xx"), ("C-o", "\n\n")] {
        let (rt, mut d, mut r, v) = setup_emacs();
        feed(&rt, &mut d, &mut r, v, &["C-u"]);
        feed(&rt, &mut d, &mut r, v, &HUGE);
        feed(&rt, &mut d, &mut r, v, &[token]);
        assert_eq!(view_text(&rt, v), "", "{token}");
        // The argument was consumed with the refusal.
        feed(&rt, &mut d, &mut r, v, &["C-u", "2", token]);
        assert_eq!(view_text(&rt, v), small, "{token}");
    }
}

/// A register holding no keys queues nothing, so the injection queue's cap
/// would never stop a counted replay of it.
#[tokio::test]
async fn a_counted_replay_of_a_blank_register_ends() {
    let (rt, mut d, mut r, v) = vim_on("abc", 0);
    rt.exec(r#"iota.register.set("a", { "  " }, false)"#)
        .unwrap();
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &HUGE);
    feed(&rt, &mut d, &mut r, v, &["@", "a"]);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(view_text(&rt, v), "abc");
}

#[tokio::test]
async fn counts_stop_growing_at_the_limit() {
    let (rt, mut d, mut r, v) = vim_on("abc", 0);
    rt.exec(
        r#"iota.state.__defs.normal.keymaps["<f9>"] = { run = function(ctx) SEEN = ctx.count end }"#,
    )
    .unwrap();
    let seen = || rt.eval::<i64>("return SEEN").unwrap();
    feed(&rt, &mut d, &mut r, v, &HUGE);
    feed(&rt, &mut d, &mut r, v, &["<f9>"]);
    assert_eq!(seen(), 99_999_999);
    // Both sides of a register prefix multiply, up to the same limit.
    feed(
        &rt,
        &mut d,
        &mut r,
        v,
        &["9", "9", "9", "9", "9", "\"", "a"],
    );
    feed(&rt, &mut d, &mut r, v, &["9", "9", "9", "9", "9", "<f9>"]);
    assert_eq!(seen(), 99_999_999);
    feed(&rt, &mut d, &mut r, v, &["1", "2", "0", "<f9>"]);
    assert_eq!(seen(), 120);
}

#[tokio::test]
async fn move_says_whether_the_caret_moved() {
    let (rt, _d, _r, v) = vim_on("ab\nc", 1);
    rt.lua().globals().set("VIEW", ViewHandle::new(v)).unwrap();
    let moved = |direction: &str| {
        rt.eval::<bool>(&format!("return VIEW:move({direction:?})"))
            .unwrap()
    };
    assert!(moved("down"));
    assert!(!moved("down"));
    assert!(!moved("right"));
    assert!(!moved("line_end"));
    assert!(moved("line_start"));
    assert!(!moved("line_start"));
    assert!(moved("up"));
    assert!(!moved("up"));
}

/// The scans written as a walk in Lua, one cluster and two calls at a time.
/// The bulk calls have to agree with this.
const STEPWISE: &str = r#"
STEP = {}
function STEP.snap(buf, start, limit)
  local pos = start
  while pos < limit do
    local nb = buf:next_boundary(pos)
    if not nb or nb > limit then break end
    pos = nb
  end
  return pos
end
function STEP.block(buf, a, b)
  local top, bot = math.min(a.line, b.line), math.max(a.line, b.line)
  local left, right = math.min(a.col, b.col), math.max(a.col, b.col)
  local sels = {}
  for line = top, bot do
    local start = buf:line_to_byte(line)
    local content = buf:line_content_len(line)
    local from = STEP.snap(buf, start, start + math.min(left, content))
    local to = STEP.snap(buf, from, start + math.min(right, content))
    sels[#sels + 1] = { anchor = from, head = to, stop = start + content }
  end
  return sels
end
function STEP.forward(buf, from, open, close)
  local len = buf:len_bytes()
  local depth, p = 1, from
  while p < len do
    p = buf:next_boundary(p) or len
    if p >= len then break end
    local c = buf:char_at(p)
    if c == open then depth = depth + 1
    elseif c == close then
      depth = depth - 1
      if depth == 0 then return p end
    end
  end
  return nil
end
function STEP.backward(buf, pos, open, close)
  local depth, p = 0, pos
  while p > 0 do
    p = buf:prev_boundary(p) or 0
    local c = buf:char_at(p)
    if c == close then depth = depth + 1
    elseif c == open then
      if depth == 0 then return p end
      depth = depth - 1
    end
  end
  return nil
end
local OPEN = { ["("] = ")", ["["] = "]", ["{"] = "}" }
local CLOSE = { [")"] = "(", ["]"] = "[", ["}"] = "{" }
function STEP.percent(buf, head)
  local line = buf:byte_to_line(head)
  local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
  local pos, ch = head, nil
  while pos < line_end do
    local c = buf:char_at(pos)
    if OPEN[c] or CLOSE[c] then ch = c; break end
    pos = buf:next_boundary(pos) or line_end
  end
  if not ch then return head, false end
  local target = OPEN[ch] and STEP.forward(buf, pos, ch, OPEN[ch])
    or STEP.backward(buf, pos, CLOSE[ch], ch)
  if not target then return head, false end
  return target, true
end
function STEP.inner_quote(buf, head, quote)
  local line = buf:byte_to_line(head)
  local start = buf:line_to_byte(line)
  local stop = start + buf:line_content_len(line)
  local spans, open, pos = {}, nil, start
  while pos < stop do
    local c = buf:char_at(pos)
    if c == "\\" then
      pos = buf:next_boundary(pos) or stop
      pos = buf:next_boundary(pos) or stop
    else
      if c == quote then
        if open then spans[#spans + 1] = { open, pos }; open = nil
        else open = pos end
      end
      pos = buf:next_boundary(pos) or stop
    end
  end
  for _, s in ipairs(spans) do
    if head >= s[1] and head <= s[2] then return buf:next_boundary(s[1]), s[2] end
  end
  for _, s in ipairs(spans) do
    if s[1] > head then return buf:next_boundary(s[1]), s[2] end
  end
  return head, head
end

local function same(what, at, got, want)
  if got ~= want then
    error(("%s at %d: got %s, the walk says %s in %q"):format(
      what, at, tostring(got), tostring(want), BUFFER:text()))
  end
end

-- Every `stride`-th position of the buffer, against the walk.
function COMPARE_BRACKETS(stride)
  local buf, len = BUFFER, BUFFER:len_bytes()
  local pos = 0
  while pos do
    for _, p in ipairs({ { "(", ")" }, { "[", "]" }, { "<", ">" }, { "«", "»" } }) do
      same("forward", pos, buf:find_unmatched(p[1], p[2], pos, "forward"), STEP.forward(buf, pos, p[1], p[2]))
      same("backward", pos, buf:find_unmatched(p[1], p[2], pos, "backward"), STEP.backward(buf, pos, p[1], p[2]))
    end
    local to, inclusive = iota.motion.__defs["%"](buf, pos, 1)
    local want, want_inclusive = STEP.percent(buf, pos)
    same("%", pos, to, want)
    same("% inclusive", pos, inclusive, want_inclusive)
    for _, quote in ipairs({ '"', "'", "`" }) do
      local got = iota.textobject.__defs["i" .. quote](buf, pos)
      local from, stop = STEP.inner_quote(buf, pos, quote)
      same("quote from", pos, got.from, from)
      same("quote to", pos, got.to, stop)
    end
    for _ = 1, stride do pos = pos and buf:next_boundary(pos) end
  end
end

function COMPARE_BLOCK(a_line, a_col, b_line, b_col)
  local a, b = { line = a_line, col = a_col }, { line = b_line, col = b_col }
  local got, want = iota.cursors.block_selections(BUFFER, a, b), STEP.block(BUFFER, a, b)
  same("rows", a_line, #got, #want)
  for i, s in ipairs(want) do
    same("anchor", i, got[i].anchor, s.anchor)
    same("head", i, got[i].head, s.head)
    same("stop", i, got[i].stop, s.stop)
  end
end
"#;

/// Xorshift, so a failure reports its seed and can be reproduced.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }

    /// Delimiters mixed with what makes byte, scalar and cluster steps differ:
    /// a combining mark, a prepended mark that takes the next character into
    /// its cluster, wide and joined characters, tabs, every line ending.
    fn text(&mut self, pieces: usize) -> String {
        const PIECES: [&str; 30] = [
            "(",
            ")",
            "(",
            ")",
            "[",
            "]",
            "{",
            "}",
            "<",
            ">",
            "«",
            "»",
            "\"",
            "\"",
            "'",
            "`",
            "\\",
            "\\",
            "\u{301}",
            "\u{600}",
            "漢",
            "👩\u{200d}🚀",
            "e\u{301}",
            "\t",
            " ",
            "word",
            "\n",
            "\n",
            "\r\n",
            "\r",
        ];
        (0..pieces)
            .map(|_| PIECES[self.below(PIECES.len())])
            .collect()
    }
}

fn expose_buffer(rt: &LuaRuntime, v: ViewId) {
    let id = {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        editor.view(v).unwrap().buffer_id()
    };
    rt.lua()
        .globals()
        .set("BUFFER", BufferHandle::new(id))
        .unwrap();
    rt.exec(STEPWISE).unwrap();
}

fn set_text(rt: &LuaRuntime, v: ViewId, text: &str) {
    let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
    let (_, buffer) = editor.view_and_buffer_mut(v).unwrap();
    let len = buffer.len_bytes();
    buffer.delete(0, len).unwrap();
    buffer.insert(0, text).unwrap();
}

#[tokio::test]
async fn bracket_and_quote_scans_agree_with_a_walk() {
    let (rt, _d, _r, v) = vim_on("", 0);
    expose_buffer(&rt, v);
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for _ in 0..60 {
        let pieces = 1 + random.below(25);
        let text = random.text(pieces);
        set_text(&rt, v, &text);
        rt.exec("COMPARE_BRACKETS(1)").unwrap();
    }
    // Long enough that the store holds it in several chunks.
    let text = random.text(1_500);
    set_text(&rt, v, &text);
    rt.exec("COMPARE_BRACKETS(331)").unwrap();
}

#[tokio::test]
async fn block_rows_agree_with_a_walk() {
    let (rt, _d, _r, v) = vim_on("", 0);
    expose_buffer(&rt, v);
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    for _ in 0..300 {
        let pieces = 1 + random.below(120);
        let text = random.text(pieces);
        set_text(&rt, v, &text);
        let lines: usize = rt.eval("return BUFFER:len_lines()").unwrap();
        for _ in 0..20 {
            let [a, b] = [random.below(lines), random.below(lines)];
            let [left, right] = [random.below(40), random.below(40)];
            rt.exec(&format!("COMPARE_BLOCK({a}, {left}, {b}, {right})"))
                .unwrap();
        }
    }
}

#[tokio::test]
async fn find_unmatched_refuses_what_cannot_nest() {
    let (rt, _d, _r, v) = vim_on("(a)", 0);
    expose_buffer(&rt, v);
    for args in [
        r#""((", ")", 0"#,
        r#""", ")", 0"#,
        r#"'"', '"', 0"#,
        r#""(", ")", 0, "up""#,
    ] {
        assert!(
            rt.exec(&format!("BUFFER:find_unmatched({args})")).is_err(),
            "{args}"
        );
    }
    // Past the end is the end.
    assert_eq!(
        rt.eval::<Option<usize>>(r#"return BUFFER:find_unmatched("(", ")", 99)"#)
            .unwrap(),
        None
    );
}

/// `cargo test --release -p iota-lua measure_scans -- --ignored --nocapture`
#[tokio::test]
#[ignore = "timing harness"]
async fn measure_scans() {
    let small = "one two three\n\nfour (five) six\n".repeat(10);
    let digits = ["3", "0", "0", "0", "0", "0", "0"];
    for last in [
        "j", "k", "w", "b", "e", "}", "{", " ", "<bs>", "l", "u", "C-r", "x", "p", "J",
    ] {
        let (rt, mut d, mut r, v) = vim_on(&small, 40);
        feed(&rt, &mut d, &mut r, v, &digits);
        let start = Instant::now();
        feed(&rt, &mut d, &mut r, v, &[last]);
        println!("3000000{last}: {:?}", start.elapsed());
    }
    let (rt, mut d, mut r, v) = vim_on(&small, 40);
    feed(&rt, &mut d, &mut r, v, &digits);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["i", "x", "<esc>"]);
    println!("3000000ix<esc>: {:?}", start.elapsed());

    let (rt, mut d, mut r, v) = vim_on(&small, 40);
    feed(&rt, &mut d, &mut r, v, &["C-v"]);
    feed(&rt, &mut d, &mut r, v, &digits);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["l"]);
    println!("block 3000000l: {:?}", start.elapsed());

    let rows = "fn frobnicate(registry: &mut Registry, name: &str) {}\n".repeat(5_000);
    let (rt, mut d, mut r, v) = vim_on(&rows, 40);
    feed(&rt, &mut d, &mut r, v, &["C-v", "4", "9", "9", "9", "j"]);
    let start = Instant::now();
    for _ in 0..5 {
        feed(&rt, &mut d, &mut r, v, &["l"]);
    }
    println!("block l over 5000 rows: {:?}", start.elapsed() / 5);

    let prose = "some words without any pair, line after line\n".repeat(1_000_000 / 45);
    let middle = prose.len() / 2 / 45 * 45;
    let (rt, mut d, mut r, v) = vim_on(&prose, middle);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["d", "i", "("]);
    println!("di( without a pair, 1 MB: {:?}", start.elapsed());
    let (rt, mut d, mut r, v) = vim_on(&format!("({prose}"), 0);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["%"]);
    println!("% without a match, 1 MB: {:?}", start.elapsed());
    let line = "word ".repeat(200_000);
    let (rt, mut d, mut r, v) = vim_on(&line, 500_000);
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["d", "i", "\""]);
    println!("di\" without quotes, 1 MB line: {:?}", start.elapsed());
    let start = Instant::now();
    feed(&rt, &mut d, &mut r, v, &["%"]);
    println!("% without a bracket, 1 MB line: {:?}", start.elapsed());
}
