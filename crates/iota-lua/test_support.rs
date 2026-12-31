//! The shared harness for the crate's Lua-level tests: runtime, dispatcher,
//! and router setup for the base, cua, and emacs packages, key feeding, and
//! readbacks.

use std::sync::Arc;
use std::time::Duration;

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use tokio::runtime::Handle;

use crate::command::Dispatcher;
use crate::keymap::{InputRouter, install, install_cua, install_emacs, install_vim};
use crate::lsp::TransportFactory;
use crate::runtime::LuaRuntime;
use crate::scheduler::Scheduler;
use crate::ui;

/// The acting connection id every test feeds under (G3-2). Single-client
/// tests use one constant; the window tests below pass explicit ids to prove
/// per-client isolation.
pub(crate) const TEST_CLIENT: u64 = 0;

/// Which keybinding package a test runtime loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Package {
    Vim,
    Emacs,
    Cua,
}

impl Package {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Package::Vim => "vim",
            Package::Emacs => "emacs",
            Package::Cua => "cua",
        }
    }
}

/// The runtime every `setup*` builds: one empty buffer in one view, the
/// dispatcher and the keymap layer, then `package`. With `lsp`, the LSP
/// layer is installed over that transport factory before the runtime files
/// load (lsp.lua binds `iota.lsp` as it loads), on the scheduler the
/// dispatcher runs; the sync debounce is long enough that no `didChange`
/// fires mid-test.
pub(crate) fn setup_package(
    package: Package,
    lsp: Option<TransportFactory>,
) -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    let mut editor = Editor::new();
    let buffer = editor.create_buffer_from_text("");
    let view = editor.open_view(buffer).unwrap();
    if package == Package::Emacs {
        let (view, buffer) = editor.view_and_buffer_mut(view).unwrap();
        view.set_visible(buffer, 0, 10, true);
    }

    let runtime = LuaRuntime::new(editor).unwrap();
    ui::install(runtime.lua()).unwrap();
    crate::register::install(runtime.lua()).unwrap();
    let scheduler = Arc::new(Scheduler::new(Handle::current()));
    let dispatcher = Dispatcher::new(Arc::clone(&scheduler));
    dispatcher.install(runtime.lua()).unwrap();
    if let Some(factory) = lsp {
        crate::lsp::install_with(runtime.lua(), scheduler, Duration::from_secs(60), factory)
            .unwrap();
    }
    install(runtime.lua()).unwrap();
    match package {
        Package::Vim => install_vim(runtime.lua()).unwrap(),
        Package::Emacs => install_emacs(runtime.lua()).unwrap(),
        Package::Cua => install_cua(runtime.lua()).unwrap(),
    }

    (runtime, dispatcher, InputRouter::new(), view)
}

/// Most tests exercise the vim package (normal mode, operators), so this
/// loads it; `baseline_default_is_neutral` builds its own neutral runtime.
pub(crate) fn setup() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    setup_package(Package::Vim, None)
}

pub(crate) fn view_text(runtime: &LuaRuntime, view: ViewId) -> String {
    let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
    let buffer_id = editor.view(view).unwrap().buffer_id();
    editor.buffer(buffer_id).unwrap().text()
}

pub(crate) fn set_state(runtime: &LuaRuntime, view: ViewId, state: &str) {
    let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
    editor.view_mut(view).unwrap().set_state(state);
}

pub(crate) fn key(
    router: &mut InputRouter,
    runtime: &LuaRuntime,
    dispatcher: &mut Dispatcher,
    view: ViewId,
    token: &str,
) {
    let text = if token.len() == 1 && !token.starts_with('<') {
        Some(token)
    } else {
        None
    };
    router
        .feed_key(runtime.lua(), dispatcher, TEST_CLIENT, view, token, text)
        .unwrap();
}

pub(crate) fn undo(rt: &LuaRuntime, v: ViewId) -> bool {
    let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
    editor.undo(v).unwrap()
}

pub(crate) fn client_requests(rt: &LuaRuntime) -> Vec<crate::client_request::ClientRequestEffect> {
    rt.lua()
        .app_data_ref::<crate::client_request::ClientRequests>()
        .unwrap()
        .drain()
}

pub(crate) fn ui_effects(rt: &LuaRuntime) -> Vec<crate::ui::UiEffect> {
    rt.lua()
        .app_data_ref::<crate::ui::UiEffects>()
        .unwrap()
        .drain()
}

/// The primary cursor's 0-based line, via the buffer directly (not
/// through Lua) so the assertion doesn't depend on the code under test.
pub(crate) fn caret_line(rt: &LuaRuntime, v: ViewId) -> usize {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(v).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    let head = view.primary().head_offset(buffer).unwrap();
    buffer.byte_to_line(head).unwrap()
}

/// Like [`setup`], but loads the opt-in cua package instead of vim. cua
/// stays in the modeless `insert` state, so tests never switch state.
pub(crate) fn setup_cua() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    setup_package(Package::Cua, None)
}

pub(crate) fn cmd(
    r: &mut InputRouter,
    rt: &LuaRuntime,
    d: &mut Dispatcher,
    v: ViewId,
    name: &str,
    args: &[&str],
) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    assert!(
        r.feed_command(rt.lua(), d, TEST_CLIENT, v, name, &args)
            .unwrap()
    );
}

pub(crate) fn setup_emacs() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
    setup_package(Package::Emacs, None)
}

/// Answer the clipboard read a yank parks on (P4-21) the way a client
/// without a clipboard does — with nothing — so the yank falls back to
/// the kill ring and resumes.
pub(crate) fn decline_clipboard(rt: &LuaRuntime, d: &mut Dispatcher) {
    for effect in client_requests(rt) {
        if let crate::client_request::ClientRequestEffect::ClipboardRead { command, .. } = effect {
            d.resolve(command, None);
        }
    }
    d.pump(rt.lua()).unwrap();
}
