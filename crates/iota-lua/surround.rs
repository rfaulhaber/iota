//! The surround package (docs/documentation_and_polish.org DP-22, RS-8):
//! its commands and functions under the shipped keybinding packages, its
//! text objects and pair registry, the extending guide's recipes loaded
//! from `docs/manual/extending.org` and driven by keys, and the scan that
//! checks the package against the documented API.

use iota_core::view::ViewId;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::keymap::{InputRouter, register_packages};
use crate::manual::{listed_entries, manual_dir};
use crate::runtime::LuaRuntime;
use crate::test_support::{
    Package, client_requests, cmd, key, set_state, setup_package, ui_effects, undo, view_text,
};
use crate::ui::UiEffect;
use crate::view::ViewHandle;

/// A runtime under `package` with the packages registered for `require`,
/// the view exposed as `TEST_VIEW`, and vim's view in normal state.
fn setup(package: Package) -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    let (rt, d, r, v) = setup_package(package, None);
    register_packages(rt.lua()).unwrap();
    rt.lua()
        .globals()
        .set("TEST_VIEW", ViewHandle::new(v))
        .unwrap();
    if package == Package::Vim {
        set_state(&rt, v, "normal");
    }
    (rt, d, r, v)
}

fn require_surround(rt: &LuaRuntime) {
    rt.exec(r#"require("surround")"#).unwrap();
}

/// Seed the buffer with `text` (replacing what is there) and leave one
/// collapsed caret at `at`.
fn seed(rt: &LuaRuntime, text: &str, at: usize) {
    rt.exec(&format!(
        "local buf = TEST_VIEW:buffer()\n\
         buf:delete(0, buf:len_bytes())\n\
         buf:insert(0, [==[{text}]==])\n\
         TEST_VIEW:set_selections({{ {{ anchor = {at}, head = {at} }} }})"
    ))
    .unwrap();
}

/// Replace the cursor set with the given `(anchor, head)` selections.
fn select(rt: &LuaRuntime, selections: &[(usize, usize)]) {
    let rows: Vec<String> = selections
        .iter()
        .map(|(a, h)| format!("{{ anchor = {a}, head = {h} }}"))
        .collect();
    rt.exec(&format!(
        "TEST_VIEW:set_selections({{ {} }})",
        rows.join(", ")
    ))
    .unwrap();
}

fn heads(rt: &LuaRuntime) -> Vec<usize> {
    rt.eval(
        "local out = {}\n\
         for i, c in ipairs(TEST_VIEW:cursors()) do out[i] = c.head end\n\
         return out",
    )
    .unwrap()
}

fn keys(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, tokens: &[&str]) {
    for token in tokens {
        key(r, rt, d, v, token);
    }
}

fn messages(rt: &LuaRuntime) -> Vec<String> {
    ui_effects(rt)
        .into_iter()
        .filter_map(|e| match e {
            UiEffect::Message(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// Type `line` into the command line and submit it: how a declared
/// parameter is answered at its prompt.
fn answer(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, line: &str) {
    r.feed_text(rt.lua(), d, crate::test_support::TEST_CLIENT, v, line)
        .unwrap();
    key(r, rt, d, v, "<cr>");
}

/// Answer the one prompt a command parked on with `text`, resuming it.
fn answer_prompt(rt: &LuaRuntime, d: &mut Dispatcher, text: &str) {
    let mut answered = false;
    for effect in client_requests(rt) {
        if let ClientRequestEffect::Prompt { command, .. } = effect {
            d.resolve(command, Some(text.to_owned()));
            answered = true;
        }
    }
    assert!(answered, "no prompt was pending");
    d.pump(rt.lua()).unwrap();
}

fn extending() -> String {
    fs_err::read_to_string(manual_dir().join("extending.org")).unwrap()
}

/// The body of the guide's named Lua block: the code a reader pastes.
fn recipe(name: &str) -> String {
    let doc = extending();
    let marker = format!("#+name: {name}\n#+begin_src lua\n");
    let start = doc
        .find(&marker)
        .unwrap_or_else(|| panic!("docs/manual/extending.org has no block named {name}"))
        + marker.len();
    let end = doc[start..].find("#+end_src").unwrap();
    doc[start..start + end].to_string()
}

/// Every Lua block in the guide, named or not.
fn lua_blocks(doc: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(start) = rest.find("#+begin_src lua\n") {
        let body = &rest[start + "#+begin_src lua\n".len()..];
        let end = body.find("#+end_src").unwrap();
        out.push(body[..end].to_string());
        rest = &body[end..];
    }
    out
}

// ── The commands ────────────────────────────────────────────────────────

#[tokio::test]
async fn add_surrounds_the_word_or_the_selection() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    seed(&rt, "say hello there", 6);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["("]);
    assert_eq!(view_text(&rt, v), "say (hello) there");
    assert_eq!(
        heads(&rt),
        [5],
        "the caret rests on the first character inside"
    );
    select(&rt, &[(4, 11)]);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["\""]);
    assert_eq!(view_text(&rt, v), "say \"(hello)\" there");
    // The closing half of a bracket names the same pair; `b` and `B` are
    // vim's aliases. Each add leaves the caret inside, on the word again.
    seed(&rt, "x", 0);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &[")"]);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["b"]);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["B"]);
    assert_eq!(view_text(&rt, v), "(({x}))");
}

#[tokio::test]
async fn a_linewise_add_closes_before_the_whole_line_ending() {
    for (ending, len) in [("\n", 1), ("\r\n", 2), ("\r", 1), ("", 0)] {
        let (rt, mut d, mut r, v) = setup(Package::Cua);
        require_surround(&rt);
        // Quoted, not `seed`: a Lua long bracket folds a CRLF to a newline.
        rt.exec(&format!(
            "TEST_VIEW:buffer():insert(0, {:?})",
            format!("word{ending}")
        ))
        .unwrap();
        rt.exec(&format!(
            r#"iota.command.define("wrap-line", function(ctx)
                 iota.surround.add(ctx, "(", function()
                   return {{ from = 0, to = {}, linewise = true }}
                 end)
               end)"#,
            4 + len
        ))
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "wrap-line", &[]);
        assert_eq!(view_text(&rt, v), format!("(word){ending}"), "{ending:?}");
    }
}

#[tokio::test]
async fn change_and_delete_find_the_innermost_enclosing_pair() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    seed(&rt, "f(\"a\", [b])", 3);
    cmd(&mut r, &rt, &mut d, v, "surround-change", &["\"", "'"]);
    assert_eq!(view_text(&rt, v), "f('a', [b])");
    select(&rt, &[(8, 8)]);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["["]);
    assert_eq!(view_text(&rt, v), "f('a', b)");
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["b"]);
    assert_eq!(view_text(&rt, v), "f'a', b");
    assert_eq!(
        heads(&rt),
        [1],
        "the caret rests on the first character inside"
    );
    // Brackets nest: the innermost pair around the caret is the one used,
    // and a caret on either half counts as inside it.
    seed(&rt, "((x))", 2);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["("]);
    assert_eq!(view_text(&rt, v), "(x)");
    select(&rt, &[(2, 2)]);
    cmd(&mut r, &rt, &mut d, v, "surround-change", &["(", "["]);
    assert_eq!(view_text(&rt, v), "[x]");
}

#[tokio::test]
async fn quotes_follow_the_line_rule_and_honour_escapes() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    // The caret's line only: the quote on the next line is not a closer.
    seed(&rt, "\"a\"\n\"b\"", 5);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["\""]);
    assert_eq!(view_text(&rt, v), "\"a\"\nb");
    // Before the first quote on the line: the first span after the caret.
    seed(&rt, "x = \"y\"", 0);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["\""]);
    assert_eq!(view_text(&rt, v), "x = y");
    // A backslash escapes the quote after it.
    seed(&rt, "\"a\\\"b\"", 4);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["\""]);
    assert_eq!(view_text(&rt, v), "a\\\"b");
}

#[tokio::test]
async fn three_cursors_edit_as_one_batch_and_one_undo_node() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    seed(&rt, "\"a\" \"b\" \"c\"", 1);
    select(&rt, &[(1, 1), (5, 5), (9, 9)]);
    cmd(&mut r, &rt, &mut d, v, "surround-change", &["\"", "("]);
    assert_eq!(view_text(&rt, v), "(a) (b) (c)");
    assert_eq!(heads(&rt), [1, 5, 9]);
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), "\"a\" \"b\" \"c\"");
    select(&rt, &[(1, 1), (5, 5), (9, 9)]);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["["]);
    assert_eq!(view_text(&rt, v), "\"[a]\" \"[b]\" \"[c]\"");
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), "\"a\" \"b\" \"c\"");
    // A cursor with no enclosing pair is skipped and reported; the others
    // still edit.
    seed(&rt, "(a) x (c)", 1);
    select(&rt, &[(1, 1), (4, 4), (7, 7)]);
    let _ = messages(&rt);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["("]);
    assert_eq!(view_text(&rt, v), "a x c");
    assert_eq!(
        messages(&rt),
        ["surround: no enclosing (…) at 1 of 3 cursors"]
    );
    // Two cursors inside the same quotes resolve to the same pair, whose
    // duplicate edits the batch drops.
    seed(&rt, "\"ab\"", 1);
    select(&rt, &[(1, 1), (2, 2)]);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["\""]);
    assert_eq!(view_text(&rt, v), "ab");
}

#[tokio::test]
async fn a_missing_pair_is_reported_and_nothing_changes() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    seed(&rt, "plain", 2);
    let _ = messages(&rt);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["\""]);
    assert_eq!(view_text(&rt, v), "plain");
    assert_eq!(messages(&rt), ["surround: no enclosing \"…\""]);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["zz"]);
    assert_eq!(view_text(&rt, v), "plain");
    assert_eq!(messages(&rt), ["surround: no pair named zz"]);
    // The functions report this by the usual convention: nil and an error
    // table.
    let (ok, code): (Option<bool>, String) = rt
        .eval(
            "local ctx = { view = TEST_VIEW, buffer = TEST_VIEW:buffer() }\n\
             local ok, err = iota.surround.delete(ctx, '\"')\n\
             return ok, err.code",
        )
        .unwrap();
    assert_eq!((ok, code.as_str()), (None, "no_pair"));
}

// ── The registry and the text objects ───────────────────────────────────

#[tokio::test]
async fn a_user_registered_pair_gets_a_key_and_text_objects() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    rt.exec(r#"iota.surround.register("**", "**", { keys = { "*" }, desc = "bold" })"#)
        .unwrap();
    seed(&rt, "say hello there", 6);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["*"]);
    assert_eq!(view_text(&rt, v), "say **hello** there");
    let inner: (usize, usize) = rt
        .eval(
            "local r = iota.op.region_textobject(TEST_VIEW:buffer(), { head = 8 }, 'i*')\n\
             return r.from, r.to",
        )
        .unwrap();
    assert_eq!(inner, (6, 11));
    let around: (usize, usize) = rt
        .eval(
            "local r = iota.op.region_textobject(TEST_VIEW:buffer(), { head = 8 }, 'a*')\n\
             return r.from, r.to",
        )
        .unwrap();
    assert_eq!(around, (4, 13));
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["*"]);
    assert_eq!(view_text(&rt, v), "say hello there");
    // Distinct multi-character halves nest like brackets; without `keys`
    // each half names the pair.
    rt.exec(r#"iota.surround.register("<<", ">>")"#).unwrap();
    seed(&rt, "<<a <<b>> c>>", 6);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["<<"]);
    assert_eq!(view_text(&rt, v), "<<a b c>>");
    select(&rt, &[(3, 3)]);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &[">>"]);
    assert_eq!(view_text(&rt, v), "a b c");
    // The listing is sorted by key and names the tag entry.
    let listed: Vec<(String, String)> = rt
        .eval::<Vec<Vec<String>>>(
            "local out = {}\n\
             for i, p in ipairs(iota.surround.pairs()) do\n\
               out[i] = { p.key, (p.tag and 'tag' or (p.open .. p.close)) .. ':' .. p.desc }\n\
             end\n\
             return out",
        )
        .unwrap()
        .into_iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    let keys: Vec<&str> = listed.iter().map(|(k, _)| k.as_str()).collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
    let row = |key: &str| {
        listed
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(row("*"), Some("****:bold"));
    assert_eq!(row("t"), Some("tag:tag"));
    assert_eq!(row("b"), Some("():parentheses"));
    assert_eq!(row("<<"), Some("<<>>:<<…>>"));
}

#[tokio::test]
async fn text_objects_defer_to_the_package_that_defined_them_first() {
    // Under vim, `i"` is vim's own object, with vim's description.
    let (rt, _d, _r, _v) = setup(Package::Vim);
    require_surround(&rt);
    let desc: String = rt
        .eval(r#"return iota.textobject.describe('i"').desc"#)
        .unwrap();
    assert_eq!(desc, "Inside the enclosing \" quotes");
    let tag: String = rt
        .eval("return iota.textobject.describe('it').desc")
        .unwrap();
    assert_eq!(tag, "Inside the enclosing tag");
    // Under the default package nothing defined them, so surround does.
    let (rt, _d, _r, _v) = setup(Package::Cua);
    require_surround(&rt);
    let desc: String = rt
        .eval(r#"return iota.textobject.describe('i"').desc"#)
        .unwrap();
    assert_eq!(desc, "Inside the enclosing double quotes");
    seed(&rt, "f(x)", 2);
    let region: (usize, usize) = rt
        .eval(
            "local r = iota.op.region_textobject(TEST_VIEW:buffer(), { head = 2 }, 'a(')\n\
             return r.from, r.to",
        )
        .unwrap();
    assert_eq!(region, (1, 4));
    let nothing: (usize, usize) = rt
        .eval(
            "local r = iota.op.region_textobject(TEST_VIEW:buffer(), { head = 0 }, 'i[')\n\
             return r.from, r.to",
        )
        .unwrap();
    assert_eq!(nothing, (0, 0), "no pair: an empty region at the caret");
}

// ── Tags ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn tags_pair_by_name_and_are_named_when_added() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    require_surround(&rt);
    seed(&rt, "<a><b>x</b></a>", 6);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["t"]);
    assert_eq!(view_text(&rt, v), "<a>x</a>");
    cmd(
        &mut r,
        &rt,
        &mut d,
        v,
        "surround-change",
        &["t", "<p class=\"c\">"],
    );
    assert_eq!(view_text(&rt, v), "<p class=\"c\">x</p>");
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["<em>"]);
    assert_eq!(view_text(&rt, v), "<p class=\"c\"><em>x</em></p>");
    // A named tag finds only that tag; a self-closing tag opens nothing.
    seed(&rt, "<div><p>a<br/>b</p></div>", 14);
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["<div>"]);
    assert_eq!(view_text(&rt, v), "<p>a<br/>b</p>");
    cmd(&mut r, &rt, &mut d, v, "surround-delete", &["t"]);
    assert_eq!(view_text(&rt, v), "a<br/>b");
    // `t` on the adding side asks for the tag; the answer may carry its
    // own angle brackets or not.
    seed(&rt, "word", 1);
    cmd(&mut r, &rt, &mut d, v, "surround-add", &["t"]);
    answer_prompt(&rt, &mut d, "<strong>");
    assert_eq!(view_text(&rt, v), "<strong>word</strong>");
    cmd(&mut r, &rt, &mut d, v, "surround-change", &["t", "t"]);
    answer_prompt(&rt, &mut d, "em class=\"x\"");
    assert_eq!(view_text(&rt, v), "<em class=\"x\">word</em>");
}

// ── The recipes ─────────────────────────────────────────────────────────

/// The vim recipe from the guide: `ysiw"`, `cs"'`, `ds'`, each repeated
/// by `.` against the current cursor, under one and three cursors.
#[tokio::test]
async fn the_vim_recipe_runs() {
    let (rt, mut d, mut r, v) = setup(Package::Vim);
    rt.exec(&recipe("recipe-vim")).unwrap();
    seed(&rt, "say hello there", 6);
    keys(&mut r, &rt, &mut d, v, &["y", "s", "i", "w", "\""]);
    assert_eq!(view_text(&rt, v), "say \"hello\" there");
    assert_eq!(heads(&rt), [5]);
    assert_eq!(
        rt.eval::<String>("return TEST_VIEW:state()").unwrap(),
        "normal"
    );
    keys(&mut r, &rt, &mut d, v, &["c", "s", "\"", "'"]);
    assert_eq!(view_text(&rt, v), "say 'hello' there");
    keys(&mut r, &rt, &mut d, v, &["d", "s", "'"]);
    assert_eq!(view_text(&rt, v), "say hello there");
    // `.` repeats the add with the region re-chosen at the new caret.
    seed(&rt, "one two", 0);
    keys(&mut r, &rt, &mut d, v, &["y", "s", "i", "w", "\""]);
    select(&rt, &[(6, 6)]);
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "\"one\" \"two\"");
    // `.` repeats a change and a delete.
    seed(&rt, "\"a\" \"b\"", 1);
    keys(&mut r, &rt, &mut d, v, &["c", "s", "\"", "'"]);
    select(&rt, &[(5, 5)]);
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "'a' 'b'");
    select(&rt, &[(1, 1)]);
    keys(&mut r, &rt, &mut d, v, &["d", "s", "'"]);
    select(&rt, &[(3, 3)]);
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "a b");
    // Three cursors, one batch.
    seed(&rt, "\"a\" \"b\" \"c\"", 1);
    select(&rt, &[(1, 1), (5, 5), (9, 9)]);
    keys(&mut r, &rt, &mut d, v, &["d", "s", "\""]);
    assert_eq!(view_text(&rt, v), "a b c");
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), "\"a\" \"b\" \"c\"");
    // A motion as the region, and a bracket text object through vim's
    // count-aware completion.
    seed(&rt, "ab cd", 0);
    keys(&mut r, &rt, &mut d, v, &["y", "s", "$", "("]);
    assert_eq!(view_text(&rt, v), "(ab cd)");
    select(&rt, &[(2, 2)]);
    keys(&mut r, &rt, &mut d, v, &["y", "s", "i", "(", "["]);
    assert_eq!(view_text(&rt, v), "([ab cd])");
    // <esc> abandons the read; the state is normal again.
    seed(&rt, "\"a\"", 1);
    keys(&mut r, &rt, &mut d, v, &["d", "s", "<esc>"]);
    assert_eq!(view_text(&rt, v), "\"a\"");
    assert_eq!(
        rt.eval::<String>("return TEST_VIEW:state()").unwrap(),
        "normal"
    );
}

/// The recipe over whole lines at the end of a buffer with no final newline,
/// where the region begins on the newline before them; and over a pair that
/// holds two cursors, which is changed once.
#[tokio::test]
async fn the_vim_recipe_wraps_a_last_paragraph_and_a_shared_pair() {
    for (text, at, want) in [
        ("one\n\ntwo\nthree", 5, "one\n\n(two\nthree)"),
        ("one\n\ntwo\nthree\n", 5, "one\n\n(two\nthree)\n"),
        ("one", 0, "(one)"),
    ] {
        let (rt, mut d, mut r, v) = setup(Package::Vim);
        rt.exec(&recipe("recipe-vim")).unwrap();
        seed(&rt, text, at);
        keys(&mut r, &rt, &mut d, v, &["y", "s", "i", "p", "("]);
        assert_eq!(view_text(&rt, v), want, "{text:?}");
    }

    let (rt, mut d, mut r, v) = setup(Package::Vim);
    rt.exec(&recipe("recipe-vim")).unwrap();
    seed(&rt, "x \"ab\" y", 3);
    select(&rt, &[(3, 3), (4, 4)]);
    keys(&mut r, &rt, &mut d, v, &["c", "s", "\"", "("]);
    assert_eq!(view_text(&rt, v), "x (ab) y");
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), "x \"ab\" y");
}

/// The tag pair through the vim recipe: `ysiwt` asks for the tag, and
/// `.` reuses the answer rather than asking again.
#[tokio::test]
async fn the_vim_recipe_asks_for_a_tag_once() {
    let (rt, mut d, mut r, v) = setup(Package::Vim);
    rt.exec(&recipe("recipe-vim")).unwrap();
    seed(&rt, "one two", 0);
    keys(&mut r, &rt, &mut d, v, &["y", "s", "i", "w", "t"]);
    answer_prompt(&rt, &mut d, "em");
    assert_eq!(view_text(&rt, v), "<em>one</em> two");
    select(&rt, &[(13, 13)]);
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "<em>one</em> <em>two</em>");
    assert!(client_requests(&rt).is_empty(), "the replay asked nothing");
    select(&rt, &[(5, 5)]);
    keys(&mut r, &rt, &mut d, v, &["c", "s", "t", "<"]);
    assert_eq!(view_text(&rt, v), "<one> <em>two</em>");
}

/// The emacs recipe: `C-c s a/c/d` name the commands, which prompt for
/// their pairs in the command line; the active region is what add wraps.
#[tokio::test]
async fn the_emacs_recipe_runs() {
    let (rt, mut d, mut r, v) = setup(Package::Emacs);
    rt.exec(&recipe("recipe-emacs")).unwrap();
    seed(&rt, "say hello there", 6);
    keys(&mut r, &rt, &mut d, v, &["C-c", "s", "a"]);
    answer(&mut r, &rt, &mut d, v, "\"");
    assert_eq!(view_text(&rt, v), "say \"hello\" there");
    select(&rt, &[(4, 11)]);
    keys(&mut r, &rt, &mut d, v, &["C-c", "s", "a"]);
    answer(&mut r, &rt, &mut d, v, "(");
    assert_eq!(view_text(&rt, v), "say (\"hello\") there");
    select(&rt, &[(7, 7)]);
    keys(&mut r, &rt, &mut d, v, &["C-c", "s", "c"]);
    answer(&mut r, &rt, &mut d, v, "\"");
    answer(&mut r, &rt, &mut d, v, "'");
    assert_eq!(view_text(&rt, v), "say ('hello') there");
    keys(&mut r, &rt, &mut d, v, &["C-c", "s", "d"]);
    answer(&mut r, &rt, &mut d, v, "(");
    assert_eq!(view_text(&rt, v), "say 'hello' there");
    assert_eq!(
        rt.eval::<String>("return TEST_VIEW:state()").unwrap(),
        "insert"
    );
}

/// The default package's recipe: the same commands under `M-s`.
#[tokio::test]
async fn the_cua_recipe_runs() {
    let (rt, mut d, mut r, v) = setup(Package::Cua);
    rt.exec(&recipe("recipe-cua")).unwrap();
    seed(&rt, "say hello there", 6);
    keys(&mut r, &rt, &mut d, v, &["M-s", "a"]);
    answer(&mut r, &rt, &mut d, v, "[");
    assert_eq!(view_text(&rt, v), "say [hello] there");
    select(&rt, &[(4, 11)]);
    keys(&mut r, &rt, &mut d, v, &["M-s", "a"]);
    answer(&mut r, &rt, &mut d, v, "`");
    assert_eq!(view_text(&rt, v), "say `[hello]` there");
    select(&rt, &[(6, 6)]);
    keys(&mut r, &rt, &mut d, v, &["M-s", "c"]);
    answer(&mut r, &rt, &mut d, v, "[");
    answer(&mut r, &rt, &mut d, v, "{");
    assert_eq!(view_text(&rt, v), "say `{hello}` there");
    keys(&mut r, &rt, &mut d, v, &["M-s", "d"]);
    answer(&mut r, &rt, &mut d, v, "`");
    assert_eq!(view_text(&rt, v), "say {hello} there");
}

/// Every Lua block the guide shows at least compiles, so no snippet a
/// reader pastes is a syntax error.
#[tokio::test]
async fn every_lua_block_in_the_guide_compiles() {
    let (rt, _d, _r, _v) = setup(Package::Vim);
    let blocks = lua_blocks(&extending());
    assert!(blocks.len() >= 10, "found {} blocks", blocks.len());
    for (i, block) in blocks.iter().enumerate() {
        rt.lua().globals().set("BLOCK", block.as_str()).unwrap();
        let err: Option<String> = rt
            .eval("local f, err = load(BLOCK, '=block'); return err")
            .unwrap();
        assert!(err.is_none(), "guide block {}: {}", i + 1, err.unwrap());
    }
}

// ── The API discipline ──────────────────────────────────────────────────

/// Lua's own string methods, which a `:name(` call in the package may be:
/// everything else called with a colon must be a documented method.
const STRING_METHODS: &[&str] = &[
    "sub", "find", "match", "gmatch", "gsub", "rep", "byte", "len", "lower", "upper", "format",
    "reverse",
];

/// DP-22: the package is written against the public API. Every `iota.*`
/// name it calls (it may not call a `__` name) and every method it calls on a
/// handle is an entry of `docs/manual/lua_api.org`.
#[test]
fn the_package_calls_only_documented_api() {
    let source =
        fs_err::read_to_string(manual_dir().join("../../runtime/surround/init.lua")).unwrap();
    let listed = listed_entries(&fs_err::read_to_string(manual_dir().join("lua_api.org")).unwrap());
    let methods: Vec<&str> = listed
        .iter()
        .filter_map(|e| e.split_once(':').map(|(_, m)| m))
        .collect();
    let mut offenders = Vec::new();
    for (number, line) in source.lines().enumerate() {
        let code = line.split("--").next().unwrap_or("");
        let bytes = code.as_bytes();
        let mut i = 0;
        while let Some(at) = code[i..].find("iota.") {
            let start = i + at;
            let end = start
                + code[start..]
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                    .unwrap_or(code.len() - start);
            let name = &code[start..end];
            if bytes.get(end) == Some(&b'(') && !listed.contains(&name.to_string()) {
                offenders.push(format!("{}: {name}", number + 1));
            }
            i = end;
        }
        let mut i = 0;
        while let Some(at) = code[i..].find(':') {
            let start = i + at + 1;
            let end = start
                + code[start..]
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(code.len() - start);
            let name = &code[start..end];
            if !name.is_empty()
                && bytes.get(end) == Some(&b'(')
                && !STRING_METHODS.contains(&name)
                && !methods.contains(&name)
            {
                offenders.push(format!("{}: :{name}", number + 1));
            }
            i = end;
        }
    }
    assert!(
        offenders.is_empty(),
        "runtime/surround/init.lua calls API the reference does not list:\n{}",
        offenders.join("\n")
    );
}

/// The scan is not vacuous: it finds the calls the package makes.
#[test]
fn the_api_scan_sees_the_calls() {
    let source =
        fs_err::read_to_string(manual_dir().join("../../runtime/surround/init.lua")).unwrap();
    for name in [
        "iota.op.run(",
        "iota.text.word_at(",
        "iota.state.define(",
        ":line_content_len(",
    ] {
        assert!(source.contains(name), "expected the package to call {name}");
    }
}
