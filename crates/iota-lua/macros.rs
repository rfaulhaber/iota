//! Keyboard macros (docs/keybinding_packages.org): the router records the keys
//! a client types while armed, and an injection queue replays tokens as ordinary
//! input when the server drains it after the segment. The tests cover the
//! neutral mechanism first, then vim's `q`/`@` and emacs's `F3`/`F4` built on
//! it.

use iota_core::view::ViewId;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::keymap::{InputRouter, MACRO_LIMIT};
use crate::runtime::LuaRuntime;
use crate::test_support::{
    TEST_CLIENT, client_requests, key, set_state, setup, setup_cua, setup_emacs, ui_effects,
    view_text,
};
use crate::ui::UiEffect;
use crate::view::ViewHandle;

/// Expose `v` to Lua as `TEST_VIEW`, and a `TEST_CTX` around it, so a chunk can arm, disarm or inject
/// against it directly — the way a package command would through `ctx.view`.
fn expose(rt: &LuaRuntime, v: ViewId) {
    rt.lua()
        .globals()
        .set("TEST_VIEW", ViewHandle::new(v))
        .unwrap();
    rt.exec(&format!(
        "TEST_CTX = {{ client = {TEST_CLIENT}, view = TEST_VIEW }}"
    ))
    .unwrap();
}

fn keys(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, tokens: &[&str]) {
    for token in tokens {
        key(r, rt, d, v, token);
    }
}

fn drain(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher) -> usize {
    r.drain_injection(rt.lua(), d, TEST_CLIENT).unwrap()
}

fn register(rt: &LuaRuntime, name: &str) -> Option<String> {
    rt.eval::<Option<String>>(&format!(
        r#"local slots = iota.register.get("{name}"); return slots and slots[1]"#
    ))
    .unwrap()
}

// ── The neutral mechanism ────────────────────────────────────────────────────

#[tokio::test]
async fn recording_captures_the_keys_fed_while_armed() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec("iota.keymap.record(TEST_CTX, true)").unwrap();
    keys(&mut r, &rt, &mut d, v, &["a", "b", "<left>", "c"]);
    let captured: Vec<String> = rt
        .eval("return iota.keymap.record(TEST_CTX, false)")
        .unwrap();
    assert_eq!(captured, ["a", "b", "<left>", "c"]);
    assert_eq!(view_text(&rt, v), "acb");
    // Disarming an idle view reports that nothing was recording.
    let again: Option<Vec<String>> = rt
        .eval("return iota.keymap.record(TEST_CTX, false)")
        .unwrap();
    assert_eq!(again, None);
}

#[tokio::test]
async fn the_arming_and_disarming_keys_are_not_recorded() {
    let (rt, mut d, mut r, v) = setup_cua();
    rt.exec(
        r#"
        CAPTURED, ARMED = nil, false
        iota.keymap.base["<f9>"] = function(ctx)
          if ARMED then
            ARMED = false
            CAPTURED = iota.keymap.record(ctx, false)
          else
            ARMED = true
            iota.keymap.record(ctx, true)
          end
        end
        "#,
    )
    .unwrap();
    keys(&mut r, &rt, &mut d, v, &["<f9>", "x", "y", "<f9>"]);
    let captured: Vec<String> = rt.eval("return CAPTURED").unwrap();
    assert_eq!(captured, ["x", "y"]);
    assert_eq!(view_text(&rt, v), "xy");
}

#[tokio::test]
async fn a_multi_key_disarming_sequence_is_left_out_entirely() {
    // The keys before the last one of a stopping chord are fed while the
    // view is still armed; the disarm drops them from the recording's tail.
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(
        r#"
        CAPTURED = nil
        iota.keymap.base["<f9>"] = {
          ["<f10>"] = function(ctx) CAPTURED = iota.keymap.record(ctx, false) end,
        }
        iota.keymap.record(TEST_CTX, true)
        "#,
    )
    .unwrap();
    keys(&mut r, &rt, &mut d, v, &["x", "<f9>", "<f10>"]);
    let captured: Vec<String> = rt.eval("return CAPTURED").unwrap();
    assert_eq!(captured, ["x"]);
}

#[tokio::test]
async fn a_key_whose_command_raises_is_still_recorded() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(r#"iota.keymap.base["<f6>"] = function() error("boom") end"#)
        .unwrap();
    rt.exec("iota.keymap.record(TEST_CTX, true)").unwrap();
    key(&mut r, &rt, &mut d, v, "x");
    // A key whose command raises was still typed, so it stays in the
    // recording.
    assert!(
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<f6>", None)
            .is_err()
    );
    key(&mut r, &rt, &mut d, v, "y");
    let captured: Vec<String> = rt
        .eval("return iota.keymap.record(TEST_CTX, false)")
        .unwrap();
    assert_eq!(captured, ["x", "<f6>", "y"]);
}

#[tokio::test]
async fn committed_text_is_not_recorded() {
    // Paste / IME commits have no key token, so they are left out of the
    // recording rather than given invented tokens.
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec("iota.keymap.record(TEST_CTX, true)").unwrap();
    key(&mut r, &rt, &mut d, v, "a");
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "pasted")
        .unwrap();
    key(&mut r, &rt, &mut d, v, "b");
    let captured: Vec<String> = rt
        .eval("return iota.keymap.record(TEST_CTX, false)")
        .unwrap();
    assert_eq!(captured, ["a", "b"]);
    assert_eq!(view_text(&rt, v), "apastedb");
}

#[tokio::test]
async fn injected_tokens_replay_as_ordinary_input_when_drained() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    assert!(
        rt.eval::<bool>(r#"return iota.keymap.inject(TEST_VIEW, { "x", "y", "<left>", "z" })"#)
            .unwrap()
    );
    // Nothing runs until the server's drain: injection is queued input.
    assert_eq!(view_text(&rt, v), "");
    assert_eq!(drain(&mut r, &rt, &mut d), 4);
    assert_eq!(view_text(&rt, v), "xzy");
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
}

#[tokio::test]
async fn replayed_keys_are_not_recorded_again() {
    // Recording `@a` must capture the two keys `@` `a`, not a's expansion —
    // otherwise replaying the new macro would run a's keys twice.
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(
        r#"iota.keymap.base["<f5>"] = function(ctx) iota.keymap.inject(ctx.view, { "x" }) end"#,
    )
    .unwrap();
    rt.exec("iota.keymap.record(TEST_CTX, true)").unwrap();
    key(&mut r, &rt, &mut d, v, "<f5>");
    assert_eq!(drain(&mut r, &rt, &mut d), 1);
    let captured: Vec<String> = rt
        .eval("return iota.keymap.record(TEST_CTX, false)")
        .unwrap();
    assert_eq!(captured, ["<f5>"]);
    assert_eq!(view_text(&rt, v), "x");
}

#[tokio::test]
async fn a_recursive_injection_stops_at_the_budget() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(
        r#"
        RUNS = 0
        iota.keymap.base["<f5>"] = function(ctx)
          RUNS = RUNS + 1
          iota.keymap.inject(ctx.view, { "<f5>" })
        end
        iota.keymap.inject(TEST_VIEW, { "<f5>" })
        "#,
    )
    .unwrap();
    assert_eq!(drain(&mut r, &rt, &mut d), MACRO_LIMIT);
    assert_eq!(rt.eval::<usize>("return RUNS").unwrap(), MACRO_LIMIT);
    // The remainder was dropped, not deferred to the next segment.
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
}

#[tokio::test]
async fn injection_beyond_the_cap_is_refused() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(&format!(
        r#"
        local batch = {{}}
        for i = 1, {MACRO_LIMIT} do batch[i] = "x" end
        OK = iota.keymap.inject(TEST_VIEW, batch)
        MORE, ERR = iota.keymap.inject(TEST_VIEW, {{ "y" }})
        "#
    ))
    .unwrap();
    assert!(rt.eval::<bool>("return OK").unwrap());
    assert!(rt.eval::<bool>("return MORE == nil").unwrap());
    assert!(rt.eval::<String>("return ERR").unwrap().contains("full"));
    assert_eq!(drain(&mut r, &rt, &mut d), MACRO_LIMIT);
    assert!(!view_text(&rt, v).contains('y'));
}

#[tokio::test]
async fn a_raising_command_aborts_the_rest_of_the_replay() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(r#"iota.keymap.base["<f6>"] = function() error("boom") end"#)
        .unwrap();
    rt.exec(r#"iota.keymap.inject(TEST_VIEW, { "x", "<f6>", "y" })"#)
        .unwrap();
    assert_eq!(drain(&mut r, &rt, &mut d), 2);
    assert_eq!(view_text(&rt, v), "x");
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
}

#[tokio::test]
async fn a_demoted_command_inside_a_macro_keeps_the_remaining_tokens_in_order() {
    // Injection is ordinary input: a replayed command that parks does not
    // hold the tokens behind it, exactly as typed keys would not wait.
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(
        r#"
        iota.keymap.base["<f7>"] = function(ctx)
          local answer = iota.prompt("? ")
          ctx.view:insert(answer or "")
        end
        iota.keymap.inject(TEST_VIEW, { "<f7>", "y" })
        "#,
    )
    .unwrap();
    assert_eq!(drain(&mut r, &rt, &mut d), 2);
    assert_eq!(view_text(&rt, v), "y");
    assert_eq!(d.parked_count(), 1);
    for effect in client_requests(&rt) {
        if let ClientRequestEffect::Prompt { command, .. } = effect {
            d.resolve(command, Some("Z".to_owned()));
        }
    }
    d.pump(rt.lua()).unwrap();
    assert_eq!(view_text(&rt, v), "yZ");
}

#[tokio::test]
async fn the_cancel_sweep_drops_queued_injection() {
    let (rt, mut d, mut r, v) = setup_cua();
    expose(&rt, v);
    rt.exec(r#"iota.keymap.inject(TEST_VIEW, { "x" })"#)
        .unwrap();
    InputRouter::clear_injection(rt.lua());
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
    assert_eq!(view_text(&rt, v), "");
}

#[tokio::test]
async fn a_capture_predicate_decides_per_keystroke() {
    // vim's `q` needs `capture` to be allowed as a predicate, so that one
    // binding can take a register name when idle and act at once when
    // recording. The explain trace evaluates it the same way.
    let (rt, mut d, mut r, v) = setup_cua();
    rt.exec(
        r#"
        WANT, LAST = true, nil
        iota.keymap.base["<f8>"] = {
          capture = function() return WANT end,
          run = function(ctx) LAST = ctx.arg or "none"; _G.ctx = ctx end,
        }
        "#,
    )
    .unwrap();
    keys(&mut r, &rt, &mut d, v, &["<f8>", "z"]);
    assert_eq!(rt.eval::<String>("return LAST").unwrap(), "z");
    assert_eq!(view_text(&rt, v), "");
    rt.exec("WANT = false").unwrap();
    keys(&mut r, &rt, &mut d, v, &["<f8>", "z"]);
    assert_eq!(rt.eval::<String>("return LAST").unwrap(), "none");
    assert_eq!(view_text(&rt, v), "z");
    assert!(
        !rt.eval::<bool>(r#"return iota.keymap.explain(ctx, { "<f8>" }).capture"#)
            .unwrap()
    );
    rt.exec("WANT = true").unwrap();
    assert!(
        rt.eval::<bool>(r#"return iota.keymap.explain(ctx, { "<f8>" }).capture"#)
            .unwrap()
    );
}

// ── vim: q{reg} / @{reg} ─────────────────────────────────────────────────────

#[tokio::test]
async fn vim_records_into_a_register_and_replays_with_a_count() {
    // Record, then replay with a count: `qa i x <esc> q 3@a`.
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(&mut r, &rt, &mut d, v, &["q", "a", "i", "x", "<esc>", "q"]);
    assert_eq!(view_text(&rt, v), "x");
    assert_eq!(register(&rt, "a").as_deref(), Some("i x <esc>"));
    keys(&mut r, &rt, &mut d, v, &["3", "@", "a"]);
    assert_eq!(drain(&mut r, &rt, &mut d), 9);
    assert_eq!(view_text(&rt, v), "xxxx");
}

#[tokio::test]
async fn vim_at_at_repeats_the_last_macro() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(
        &mut r,
        &rt,
        &mut d,
        v,
        &["q", "a", "i", "x", "<esc>", "q", "@", "a"],
    );
    drain(&mut r, &rt, &mut d);
    keys(&mut r, &rt, &mut d, v, &["@", "@"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "xxx");
}

#[tokio::test]
async fn vim_q_while_recording_stops_without_taking_a_register() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(
        &mut r,
        &rt,
        &mut d,
        v,
        &["q", "a", "i", "x", "<esc>", "q", "x"],
    );
    // Had the second `q` captured `x` as a register name, the `x` under the
    // caret would still be there.
    assert_eq!(view_text(&rt, v), "");
    assert_eq!(register(&rt, "a").as_deref(), Some("i x <esc>"));
}

#[tokio::test]
async fn vim_recording_is_shown_in_the_status() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(&mut r, &rt, &mut d, v, &["q", "a"]);
    assert!(
        ui_effects(&rt)
            .iter()
            .any(|e| matches!(e, UiEffect::Status(s) if s == "recording @a"))
    );
    key(&mut r, &rt, &mut d, v, "q");
    assert!(
        ui_effects(&rt)
            .iter()
            .any(|e| matches!(e, UiEffect::Status(s) if s.is_empty()))
    );
}

#[tokio::test]
async fn vim_uppercase_register_appends_to_the_macro() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(&mut r, &rt, &mut d, v, &["q", "a", "i", "x", "<esc>", "q"]);
    keys(&mut r, &rt, &mut d, v, &["q", "A", "i", "y", "<esc>", "q"]);
    assert_eq!(view_text(&rt, v), "yx");
    assert_eq!(register(&rt, "a").as_deref(), Some("i x <esc> i y <esc>"));
    keys(&mut r, &rt, &mut d, v, &["@", "a"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "yxyx");
}

#[tokio::test]
async fn vim_space_round_trips_through_the_register() {
    // Tokens are space-joined in the register, so the space key itself is
    // spelled `<space>` there and parsed back on replay.
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(&mut r, &rt, &mut d, v, &["q", "a", "i", " ", "<esc>", "q"]);
    assert_eq!(register(&rt, "a").as_deref(), Some("i <space> <esc>"));
    keys(&mut r, &rt, &mut d, v, &["@", "a"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "  ");
}

#[tokio::test]
async fn vim_replaying_an_empty_register_says_so() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    keys(&mut r, &rt, &mut d, v, &["@", "z"]);
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
    assert!(
        ui_effects(&rt)
            .iter()
            .any(|e| matches!(e, UiEffect::Message(s) if s.contains("empty")))
    );
}

#[tokio::test]
async fn vim_recursive_macro_terminates() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    // While recording into `a`, `@a` replays the (empty) old `a`; afterward
    // `a` holds `@ a` and calls itself until the budget runs out.
    keys(&mut r, &rt, &mut d, v, &["q", "a", "@", "a", "q"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(register(&rt, "a").as_deref(), Some("@ a"));
    keys(&mut r, &rt, &mut d, v, &["@", "a"]);
    assert_eq!(drain(&mut r, &rt, &mut d), MACRO_LIMIT);
    assert_eq!(view_text(&rt, v), "");
}

// ── emacs: F3 / F4 / C-x ( ) e ───────────────────────────────────────────────

#[tokio::test]
async fn emacs_f3_records_and_f4_stops_then_replays() {
    let (rt, mut d, mut r, v) = setup_emacs();
    keys(&mut r, &rt, &mut d, v, &["<f3>", "x", "<f4>"]);
    assert_eq!(view_text(&rt, v), "x");
    key(&mut r, &rt, &mut d, v, "<f4>");
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "xx");
}

#[tokio::test]
async fn emacs_c_x_chords_record_and_replay() {
    let (rt, mut d, mut r, v) = setup_emacs();
    keys(&mut r, &rt, &mut d, v, &["C-x", "(", "y", "C-x", ")"]);
    assert_eq!(view_text(&rt, v), "y");
    keys(&mut r, &rt, &mut d, v, &["C-x", "e"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "yy");
}

#[tokio::test]
async fn emacs_universal_argument_repeats_the_macro() {
    let (rt, mut d, mut r, v) = setup_emacs();
    keys(&mut r, &rt, &mut d, v, &["<f3>", "x", "<f4>"]);
    keys(&mut r, &rt, &mut d, v, &["C-u", "3", "<f4>"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "xxxx");
}

#[tokio::test]
async fn emacs_replay_with_no_macro_says_so() {
    let (rt, mut d, mut r, v) = setup_emacs();
    key(&mut r, &rt, &mut d, v, "<f4>");
    assert_eq!(drain(&mut r, &rt, &mut d), 0);
    assert!(
        ui_effects(&rt)
            .iter()
            .any(|e| matches!(e, UiEffect::Message(s) if s.contains("No keyboard macro")))
    );
}

#[tokio::test]
async fn emacs_the_closing_chord_is_not_part_of_the_macro() {
    // The closing chord's `C-x` is fed while armed. Left in the macro, it would
    // leave `C-x` pending after a replay, so that prefix would consume the next
    // key (`C-u`) and the digit after it would self-insert.
    let (rt, mut d, mut r, v) = setup_emacs();
    keys(&mut r, &rt, &mut d, v, &["C-x", "(", "y", "C-x", ")"]);
    keys(&mut r, &rt, &mut d, v, &["C-x", "e"]);
    drain(&mut r, &rt, &mut d);
    assert_eq!(view_text(&rt, v), "yy");
    assert!(
        rt.eval::<bool>("return iota.keymap.pending(TEST_VIEW) == nil")
            .unwrap_or(true)
    );
    keys(&mut r, &rt, &mut d, v, &["C-u", "3", "z"]);
    assert_eq!(view_text(&rt, v), "yyzzz");
}

// ── docs/commands.org: a read is a continuation, so a macro replays it ───────

/// A recorded invocation that read two parameters replays exactly: every
/// answer is a key, every continuation is synchronous, so the replayed keys
/// land in the reader and not in the resting state.
#[tokio::test]
async fn a_two_prompt_invocation_replays_from_a_macro() {
    let (rt, mut d, mut r, v) = setup();
    expose(&rt, v);
    rt.exec(
        r#"
        CALLS = {}
        iota.command.define("pair", function(ctx, a, b)
          CALLS[#CALLS + 1] = a .. "|" .. b
        end, { params = { { "a", prompt = "A: " }, { "b", prompt = "B: " } } })
        "#,
    )
    .unwrap();
    set_state(&rt, v, "normal");
    let invocation = [
        ":", "p", "a", "i", "r", "<cr>", "x", "<cr>", "y", "z", "<cr>",
    ];
    keys(&mut r, &rt, &mut d, v, &invocation);
    assert_eq!(
        rt.eval::<Vec<String>>("return CALLS").unwrap(),
        ["x|yz"],
        "typed live"
    );
    // Replay the same keys as an injected batch (what `@a` feeds).
    let tokens: Vec<String> = invocation.iter().map(|t| format!("{t:?}")).collect();
    rt.exec(&format!(
        "iota.keymap.inject(TEST_VIEW, {{ {} }})",
        tokens.join(", ")
    ))
    .unwrap();
    assert_eq!(drain(&mut r, &rt, &mut d), invocation.len());
    assert_eq!(
        rt.eval::<Vec<String>>("return CALLS").unwrap(),
        ["x|yz", "x|yz"],
        "replayed exactly"
    );
    assert_eq!(
        rt.eval::<String>("return TEST_VIEW:state()").unwrap(),
        "normal"
    );
}
