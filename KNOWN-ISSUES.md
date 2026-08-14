# Known Issues — alpha

The alpha checkpoint's scope triage (`iota-project-plan.org`, AC-2,
2026-07-28) ruled these documented known issues: real gaps an early
adopter will notice, shipped deliberately rather than blocking the
release. Each entry names the design section that owns the future fix.

## Injections highlight — but only highlight

Embedded languages parse and highlight through the injection forest
(`docs/treesitter.md` §11, slice TS-7): a ```rust fence renders with
real rust highlighting, markdown inline emphasis styles through the
inline grammar, toml front-matter works. What does not cross the layer
boundary yet is everything else — structural navigation, text objects,
and indentation read the root tree only (TS7-7), so inside a fence they
see markdown structure, not the fence's language. And a fence in a
language without a bundled grammar stays unstyled entirely (TS7-2's
silent-skip rule); rust, lua, markdown, toml, and json ship today.

## Mouse-drag window resize

Windows resize from the keyboard and from Lua (`docs/tui.md` §W-1):
vim's `C-w +`/`-`/`<`/`>` chords, the neutral `resize-window` command,
the `iota.window.resize` primitive, and layout save/restore as plain
Lua tables. The missing piece is the mouse gesture — dragging a window
separator does nothing. The primitive the gesture would drive exists;
the TUI drag handler does not.

## Style table does not replay to late-joining clients

A daemon serving multiple connections sends newly interned style
entries only to whichever connection renders first after the intern:
`take_new_styles` drains a runtime-global queue (found 2026-08-13 by
the GC-0 GUI spikes, `docs/gui.md` §5). A client that connects after
highlighting has been attached receives spans whose `StyleId`s it was
never announced and renders them unstyled. Single-client sessions —
the default in-process editor and a lone TUI over the socket — never
hit this. The fix is per-connection style-table bookkeeping (replay the
interned table on `Hello`, or track a per-connection high-water mark);
it lands with the first slice that needs two styled clients at once,
at latest LS-3's diagnostics paint across a mirror pair.
