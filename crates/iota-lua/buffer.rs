use iota_core::{
    buffer::{BufferId, DiskState},
    edit::{ByteRange, EditOp},
    editor::Editor,
    error::Error as CoreError,
    mark::{Bias, MarkId},
    search::{SearchQuery, SearchSpec},
    unit::{Direction, TextUnit},
};
use mlua::{IntoLuaMulti, Table, UserData};
use slotmap::Key;

use super::error::LuaResultExt;
use super::io_effects;
use super::replace_jobs;
use super::stale;
use super::syntax;
use crate::view::{ViewHandle, io_refusal};

#[derive(Debug)]
pub struct BufferHandle {
    id: BufferId,
}

impl BufferHandle {
    pub(crate) fn new(id: BufferId) -> Self {
        Self { id }
    }

    pub(crate) fn id(&self) -> BufferId {
        self.id
    }

    /// Borrow the buffer immutably and pass it to `f`.
    fn with_buffer<T>(
        &self,
        lua: &mlua::Lua,
        f: impl FnOnce(&iota_core::buffer::Buffer) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let state = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buf = state
            .buffer(self.id)
            .ok_or_else(|| mlua::Error::external("buffer closed"))?;
        f(buf)
    }

    /// Borrow the buffer mutably and pass it to `f`.
    fn with_buffer_mut<T>(
        &self,
        lua: &mlua::Lua,
        f: impl FnOnce(&mut iota_core::buffer::Buffer) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let mut state = lua
            .app_data_mut::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buf = state
            .buffer_mut(self.id)
            .ok_or_else(|| mlua::Error::external("buffer closed"))?;
        f(buf)
    }
}

/// One half of a pair as [`Buffer::find_unmatched`](iota_core::buffer::Buffer::find_unmatched)
/// takes it: exactly one character.
fn delimiter(text: &str) -> mlua::Result<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c),
        _ => Err(mlua::Error::external(format!(
            "find_unmatched: a delimiter is one character, not {text:?}"
        ))),
    }
}

/// A Lua handle to one mark in one buffer (DESIGN §4.3).
///
/// Marks are buffer resources freed explicitly via `free()`, the same
/// convention cursors follow; a handle dropped without `free()` leaks its
/// mark until the buffer closes.
#[derive(Debug)]
pub struct MarkHandle {
    buffer: BufferId,
    mark: MarkId,
}

impl UserData for MarkHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        // Reading a mark is how a resumed command is meant to re-enter: the
        // remapped offset is only meaningful against the buffer's current
        // state, so the read re-synchronizes the staleness guard ("mark-based
        // operations succeed", DESIGN §15 invariant 6).
        methods.add_method("position", |lua, this, ()| {
            let state = lua
                .app_data_ref::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let buf = state
                .buffer(this.buffer)
                .ok_or_else(|| mlua::Error::external("buffer closed"))?;
            let offset = buf
                .mark_offset(this.mark)
                .ok_or_else(|| mlua::Error::external("mark was freed"))?;
            let version = buf.version();
            drop(state);
            stale::bless(lua, this.buffer, version);
            Ok(offset)
        });

        // Idempotent: freeing an already-freed mark is a no-op, so cleanup
        // paths need not track liveness.
        methods.add_method("free", |lua, this, ()| {
            let mut state = lua
                .app_data_mut::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            if let Some(buf) = state.buffer_mut(this.buffer) {
                buf.remove_mark(this.mark);
            }
            Ok(())
        });
    }
}

fn node_table(lua: &mlua::Lua, node: &iota_treesitter::NodeInfo) -> mlua::Result<mlua::Table> {
    let t = lua.create_table()?;
    t.set("kind", node.kind)?;
    t.set("from", node.start)?;
    t.set("to", node.end)?;
    t.set("named", node.named)?;
    Ok(t)
}

fn parse_bias(bias: Option<&str>) -> mlua::Result<Bias> {
    match bias {
        None | Some("before") => Ok(Bias::Before),
        Some("after") => Ok(Bias::After),
        Some(other) => Err(mlua::Error::external(format!(
            "invalid mark bias {other:?} (expected \"before\" or \"after\")"
        ))),
    }
}

/// Parse the `unit` option that all the stepping methods accept
/// (docs/text-units.org TU-2): absent or `"grapheme"` is the extended
/// grapheme cluster, `"char"` the Unicode scalar.
pub(crate) fn parse_unit(unit: Option<&str>) -> mlua::Result<TextUnit> {
    match unit {
        None | Some("grapheme") => Ok(TextUnit::Grapheme),
        Some("char") => Ok(TextUnit::Char),
        Some(other) => Err(mlua::Error::external(format!(
            "invalid text unit {other:?} (expected \"grapheme\" or \"char\")"
        ))),
    }
}

impl UserData for BufferHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        // Positional methods (offset, range, or line-index arguments) consult
        // the staleness guard (DESIGN §4.2): inside a resumed segment of a
        // demoted command, using a position against a buffer whose version
        // advanced while the command was parked raises `E_STALE`. Mutations
        // that pass the check re-synchronize the guard afterward — the
        // buffer was provably clean, so the new version is the command's own.
        methods.add_method("insert", |lua, this, (offset, text): (usize, String)| {
            this.with_buffer_mut(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.insert(offset, &text).to_lua()?;
                stale::bless(lua, this.id, buf.version());
                Ok(())
            })
        });

        methods.add_method("delete", |lua, this, (start, end): (usize, usize)| {
            this.with_buffer_mut(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.delete(start, end).to_lua()?;
                stale::bless(lua, this.id, buf.version());
                Ok(())
            })
        });

        // The yield-forbidden apply segment (DESIGN §4.2). Running `body` in a
        // child coroutine means a stray `coroutine.yield` (e.g. an
        // `iota.async.*` call) surfaces here as a status of `Resumable`, which
        // we reject so that the enclosing command is not suspended mid-apply.
        // `body` edits through the buffer handle it closes over.
        methods.add_method("transact", |lua, _this, body: mlua::Function| {
            let thread = lua.create_thread(body)?;
            let _: mlua::MultiValue = thread.resume(())?;
            match thread.status() {
                mlua::ThreadStatus::Resumable => Err(mlua::Error::external(
                    "yield is not allowed inside buffer:transact (the apply segment must not block)",
                )),
                _ => Ok(()),
            }
        });

        methods.add_method("text", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.text()))
        });

        methods.add_method("slice", |lua, this, (start, end): (usize, usize)| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.slice(start, end).to_lua()
            })
        });

        methods.add_method("char_at", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                Ok(buf.char_at(offset).to_lua()?.to_string())
            })
        });

        // The text-shape predicates. Unlike every other positional method
        // these do not consult the staleness guard and never raise. They
        // answer "could this span be that text" for a position the caller is
        // not sure about (a completion accept probing each cursor), so a bad
        // position returns `false`.
        methods.add_method("is_char_boundary", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| Ok(buf.is_char_boundary(offset)))
        });

        methods.add_method(
            "matches_before",
            |lua, this, (offset, text): (usize, String)| {
                this.with_buffer(lua, |buf| Ok(buf.matches_before(offset, &text)))
            },
        );

        methods.add_method(
            "matches_after",
            |lua, this, (offset, text): (usize, String)| {
                this.with_buffer(lua, |buf| Ok(buf.matches_after(offset, &text)))
            },
        );

        // Boundary stepping, for Lua motions that walk the text one unit at a
        // time — a grapheme cluster unless `unit` is "char" (docs/text-units.org
        // TU-2). `nil` at the buffer's ends.
        methods.add_method(
            "next_boundary",
            |lua, this, (offset, unit): (usize, Option<String>)| {
                let unit = parse_unit(unit.as_deref())?;
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    Ok(buf.next_boundary(offset, unit))
                })
            },
        );

        methods.add_method(
            "prev_boundary",
            |lua, this, (offset, unit): (usize, Option<String>)| {
                let unit = parse_unit(unit.as_deref())?;
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    Ok(buf.prev_boundary(offset, unit))
                })
            },
        );

        methods.add_method(
            "snap_to_boundary",
            |lua, this, (offset, unit): (usize, Option<String>)| {
                let unit = parse_unit(unit.as_deref())?;
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    Ok(buf.snap_to_boundary(offset, unit))
                })
            },
        );

        // A rectangle's rows in one call: per line of `first..=last`, where
        // the byte columns `left` and `right` fall and where the line ends.
        // The whole block takes one crossing, because a visual-block motion
        // re-derives it on every key.
        methods.add_method(
            "row_spans",
            |lua, this, (first, last, left, right, unit): (usize, usize, usize, usize, Option<String>)| {
                let unit = parse_unit(unit.as_deref())?;
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    let spans = buf.row_spans(first..=last, left, right, unit).to_lua()?;
                    let rows = lua.create_table_with_capacity(spans.len(), 0)?;
                    for (i, span) in spans.iter().enumerate() {
                        let row = lua.create_table_with_capacity(0, 3)?;
                        row.raw_set("from", span.from)?;
                        row.raw_set("to", span.to)?;
                        row.raw_set("stop", span.end)?;
                        rows.raw_set(i + 1, row)?;
                    }
                    Ok(rows)
                })
            },
        );

        // The bracket scan: the first `close` after `offset`, or with `dir`
        // "backward" the first `open` before it, that no nested pair accounts
        // for. A pass over the text here rather than a character at a time
        // from Lua, since a bracket with no partner is looked for to the end
        // of the buffer.
        methods.add_method(
            "find_unmatched",
            |lua, this, (open, close, offset, dir): (String, String, usize, Option<String>)| {
                let (open, close) = (delimiter(&open)?, delimiter(&close)?);
                if open == close {
                    return Err(mlua::Error::external(
                        "find_unmatched: a pair with equal halves does not nest",
                    ));
                }
                let direction = match dir.as_deref() {
                    None | Some("forward") => Direction::Forward,
                    Some("backward") => Direction::Backward,
                    Some(other) => {
                        return Err(mlua::Error::external(format!(
                            "find_unmatched: unknown direction: {other}"
                        )));
                    }
                };
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    Ok(buf.find_unmatched(open, close, offset, direction, TextUnit::default()))
                })
            },
        );

        methods.add_method("line", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.line(idx).to_lua()
            })
        });

        methods.add_method("len_bytes", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.len_bytes()))
        });

        methods.add_method("len_lines", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.len_lines()))
        });

        methods.add_method("is_empty", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_empty()))
        });

        // Stable per-buffer identity (mirrors `view:id()`): the key a package
        // uses to scope buffer-local Lua state such as vim's named-mark table.
        methods.add_method("id", |_lua, this, ()| Ok(this.id.data().as_ffi()));

        methods.add_method("line_content_len", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.line_content_len_bytes(idx).to_lua()
            })
        });

        // Mark-backed diagnostic reads (docs/lsp.org L-6/§6): the marks remap
        // with every edit, so offsets are always current and no staleness
        // guard applies. `range` (`{ from =, to = }`) clips to diagnostics
        // overlapping `[from, to)`.
        methods.add_method("diagnostics", |lua, this, range: Option<mlua::Table>| {
            let range = match range {
                Some(t) => Some((
                    t.get::<Option<usize>>("from")?.unwrap_or(0),
                    t.get::<Option<usize>>("to")?.unwrap_or(usize::MAX),
                )),
                None => None,
            };
            this.with_buffer(lua, |buf| {
                let list = lua.create_table()?;
                let rows = crate::diagnostics::rows(lua, buf, this.id, range);
                for (i, row) in rows.iter().enumerate() {
                    let entry = lua.create_table()?;
                    entry.set("from", row.from)?;
                    entry.set("to", row.to)?;
                    entry.set("severity", row.severity.name())?;
                    entry.set("message", row.message.as_str())?;
                    if let Some(code) = &row.code {
                        entry.set("code", code.as_str())?;
                    }
                    list.set(i + 1, entry)?;
                }
                Ok(list)
            })
        });

        // Per-severity totals for statuslines; `clipped` reports that the set
        // went past the publish cap, where the highest-severity entries are
        // the ones kept.
        methods.add_method("diagnostic_counts", |lua, this, ()| {
            let (counts, clipped) = crate::diagnostics::counts(lua, this.id);
            let t = lua.create_table()?;
            t.set("error", counts[0])?;
            t.set("warning", counts[1])?;
            t.set("info", counts[2])?;
            t.set("hint", counts[3])?;
            t.set("clipped", clipped)?;
            Ok(t)
        });

        // Styling that belongs to the buffer (docs/display.org DV-17), as
        // opposed to a view's overlays: it moves with its text, and every
        // window on the buffer shows it.
        methods.add_method(
            "set_decorations",
            |lua, this, (namespace, items): (String, Table)| {
                crate::decorations::set(lua, this.id, namespace, &items)
            },
        );

        methods.add_method(
            "add_decorations",
            |lua, this, (namespace, items): (String, Table)| {
                crate::decorations::add(lua, this.id, namespace, &items)
            },
        );

        methods.add_method("clear_decorations", |lua, this, namespace: String| {
            crate::decorations::clear(lua, this.id, namespace)
        });

        methods.add_method("byte_to_line", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.byte_to_line(offset).to_lua()
            })
        });

        methods.add_method("byte_to_line_col", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.byte_to_line_col(offset).to_lua()
            })
        });

        methods.add_method(
            "line_col_to_byte",
            |lua, this, (line, col): (usize, usize)| {
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    buf.line_col_to_byte(line, col).to_lua()
                })
            },
        );

        methods.add_method("line_to_byte", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                buf.line_to_byte(idx).to_lua()
            })
        });

        // The clamping counterpart to `line_col_to_byte` (G4-5): a click can
        // land anywhere, so out-of-range input is clamped rather than
        // rejected. Infallible, so there is nothing to bless beyond the
        // leading staleness check.
        methods.add_method(
            "position_to_offset",
            |lua, this, (line, col): (usize, usize)| {
                this.with_buffer(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    Ok(buf.position_to_offset(line, col))
                })
            },
        );

        // The staleness escape hatches and the mark methods (DESIGN §4.2-4.3).
        methods.add_method("version", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.version()))
        });

        methods.add_method("sync", |lua, this, ()| {
            let version = this.with_buffer(lua, |buf| Ok(buf.version()))?;
            stale::bless(lua, this.id, version);
            Ok(())
        });

        methods.add_method(
            "create_mark",
            |lua, this, (offset, bias): (usize, Option<String>)| {
                let bias = parse_bias(bias.as_deref())?;
                this.with_buffer_mut(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    let mark = buf.create_mark(offset, bias).to_lua()?;
                    Ok(MarkHandle {
                        buffer: this.id,
                        mark,
                    })
                })
            },
        );

        methods.add_method("file_path", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.file_path().map(|p| p.to_string())))
        });

        methods.add_method("set_file_path", |lua, this, path: Option<String>| {
            this.with_buffer_mut(lua, |buf| {
                buf.set_file_path(path.map(camino::Utf8PathBuf::from));
                Ok(())
            })
        });

        // The name given to the buffer, or nil (docs/display.org DV-19).
        // `iota.buffer.name` falls back to the path.
        methods.add_method("name", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.display_name().map(str::to_owned)))
        });

        methods.add_method("set_name", |lua, this, name: Option<String>| {
            this.with_buffer_mut(lua, |buf| {
                buf.set_display_name(name);
                Ok(())
            })
        });

        methods.add_method("set_cell_grid", |lua, this, on: bool| {
            this.with_buffer_mut(lua, |buf| {
                buf.set_cell_grid(on);
                Ok(())
            })
        });

        methods.add_method("is_modified", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_modified()))
        });

        methods.add_method("acknowledge_lossy_load", |lua, this, ()| {
            this.with_buffer_mut(lua, |buf| {
                buf.acknowledge_lossy_load();
                Ok(())
            })
        });

        methods.add_method("is_lossy_load", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_lossy_load()))
        });

        // How the file on disk compares with what this buffer last read or
        // wrote (WS-16): `"in_sync"`, `"changed"` or `"removed"`.
        methods.add_method("disk_state", |lua, this, ()| {
            this.with_buffer(lua, |buf| {
                Ok(match buf.disk_state() {
                    DiskState::InSync => "in_sync",
                    DiskState::Changed => "changed",
                    DiskState::Removed => "removed",
                })
            })
        });

        // ── View-less file IO (docs/lsp.org L-9) ──────────────────────────
        // The buffer-level halves of the save/open effects, for detached
        // buffers a workspace-edit gather creates: same staging protocol as
        // the `view:` methods, minus the acting view's cursor normalize.

        methods.add_method("stage_read", |lua, this, path: String| {
            this.with_buffer(lua, |_| Ok(()))?;
            io_effects::stage_read(lua, camino::Utf8PathBuf::from(path))
        });

        // Apply a completed open: replace the content as one undo node and
        // adopt path/encoding/lossy. Cursors of any views on the buffer
        // follow through mark remapping; there is no acting view to clamp.
        //
        // `opts.must_exist` turns a read that found no file into an error and
        // leaves the buffer untouched: a reload must not empty a buffer whose
        // file was deleted since the read was staged (WS-17).
        methods.add_method("apply_load", |lua, this, args: (u64, Option<Table>)| {
            let (token, opts) = args;
            let must_exist = opts
                .as_ref()
                .map(|opts| opts.get::<Option<bool>>("must_exist"))
                .transpose()?
                .flatten()
                .unwrap_or(false);
            let Some(loaded) = io_effects::consume_loaded(lua, token) else {
                return io_refusal(
                    lua,
                    "stale_token",
                    "no loaded file for this token".to_owned(),
                );
            };
            if must_exist && loaded.new_file {
                return io_refusal(
                    lua,
                    "not_found",
                    format!("{} no longer exists", loaded.path),
                );
            }
            let io_effects::LoadedFile {
                path,
                text,
                encoding: file_encoding,
                lossy,
                identity,
                new_file,
            } = loaded;
            let mut editor = lua
                .app_data_mut::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let fresh = editor
                .buffer(this.id)
                .is_some_and(|b| b.len_bytes() == 0 && !b.has_undo_history());
            let replaced = editor.transact_buffer(this.id, |buf| {
                let len = buf.len_bytes();
                let mut ops = Vec::new();
                if len > 0 {
                    ops.push(EditOp::Delete { range: 0..len });
                }
                if !text.is_empty() {
                    ops.push(EditOp::Insert { at: 0, text });
                }
                if !ops.is_empty() {
                    buf.apply(&ops)?;
                }
                buf.record_load(file_encoding, lossy);
                Ok(())
            });
            if let Err(err) = replaced {
                return io_refusal(lua, "io_apply", format!("open failed: {err}"));
            }
            let Some(buf) = editor.buffer_mut(this.id) else {
                return io_refusal(lua, "no_buffer", "buffer closed".to_owned());
            };
            // The same rule as the view-side `apply_load`: a load into a fresh
            // buffer is the base state, and a load over history is one undo
            // node.
            if fresh {
                buf.clear_undo_history();
            }
            buf.set_file_path(Some(path.clone()));
            buf.set_disk_identity(identity);
            buf.set_modified(false);
            let status = if new_file {
                format!("\"{path}\" [new file]")
            } else {
                format!("opened {path}")
            };
            status.into_lua_multi(lua)
        });

        // The same save as the view methods' (`crate::view::prepare_save`), for
        // a buffer that no view shows. It always writes to the buffer's own
        // path.
        methods.add_method("stage_save", |lua, this, opts: Option<Table>| {
            let consent = crate::view::parse_consent(opts.as_ref())?;
            let prepared = this.with_buffer(lua, |buf| {
                Ok(crate::view::prepare_save(this.id, buf, None, consent))
            })?;
            crate::view::stage_prepared(lua, prepared)
        });
        methods.add_method("commit_save", |lua, _this, token: u64| {
            crate::view::commit_save(lua, token)
        });

        // Close the buffer, discarding every view on it. Idempotent: closing a
        // dead handle is a no-op.
        methods.add_method("close", |lua, this, ()| close(lua, this.id));

        // Every live view on the buffer, whichever client owns it, sorted by
        // id — the view set is a hash set, and a caller that walks it (a
        // reload re-placing each view's carets) should not depend on its
        // iteration order. Raises on a dead buffer like the other reads.
        methods.add_method("views", |lua, this, ()| {
            this.with_buffer(lua, |_| Ok(()))?;
            let editor = lua
                .app_data_ref::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let mut ids: Vec<_> = editor.views_of(this.id).collect();
            ids.sort();
            Ok(ids.into_iter().map(ViewHandle::new).collect::<Vec<_>>())
        });

        // ── Syntax (docs/treesitter.org §5) ───────────────────────────────

        // Attach a grammar (full parse now, incremental afterward); `nil`
        // detaches. An unknown language is a programmer error and raises.
        methods.add_method("set_language", |lua, this, name: Option<String>| {
            let Some(name) = name else {
                syntax::remove(lua, this.id);
                crate::highlight::detach(lua, this.id);
                return Ok(());
            };
            // The registry check stays synchronous and raising: an unknown
            // grammar must fail the call itself, never turn into a background
            // job that fails silently (docs/async-loop.org §4). It is checked
            // before the path split so that the raise cannot move off-thread.
            if iota_treesitter::language(&name).is_none() {
                return Err(mlua::Error::external(
                    iota_treesitter::Error::UnknownLanguage(name),
                ));
            }
            let byte_len = this.with_buffer(lua, |buf| Ok(buf.len_bytes()))?;
            match crate::syntax_jobs::background_threshold(lua) {
                // Expensive attach with the background machinery installed:
                // snapshot and parse off-thread (docs/async-loop.org AL1-6). The
                // call returns immediately; the buffer reads detached until
                // install_ready lands the tree.
                Some(threshold) if byte_len > threshold => {
                    let (store, version) = this.with_buffer_mut(lua, |buf| {
                        // Discard history that predates the snapshot. This is
                        // the background counterpart of Syntax::new discarding
                        // the edit log.
                        let _ = buf.take_syntax_edits();
                        Ok((buf.snapshot_store(), buf.version()))
                    })?;
                    let generation = syntax::begin_pending(lua, this.id, &name);
                    crate::syntax_jobs::spawn(lua, this.id, name, generation, store, version);
                    Ok(())
                }
                // Cheap attach, or no background machinery (headless, tests):
                // parse in full, inline.
                _ => {
                    let built = this.with_buffer_mut(lua, |buf| {
                        iota_treesitter::Syntax::new(&name, buf).map_err(mlua::Error::external)
                    })?;
                    syntax::put(lua, this.id, built);
                    crate::highlight::attach(lua, this.id, &name)?;
                    Ok(())
                }
            }
        });

        methods.add_method("language", |lua, this, ()| {
            Ok(syntax::language_of(lua, this.id))
        });

        // The smallest named node covering `[from, to]` (`to` defaults to
        // `from`) as a plain `{ kind, from, to, named }` table — computed
        // fresh, never retained, so nothing dangles when the tree is
        // replaced. `{ ancestors = true }` returns the named chain instead,
        // innermost first. `nil` when no language is attached.
        methods.add_method(
            "syntax_node_at",
            |lua, this, (from, to, opts): (usize, Option<usize>, Option<mlua::Table>)| {
                let Some(mut syn) = syntax::take(lua, this.id) else {
                    return Ok(mlua::Value::Nil);
                };
                // Sync the tree to the buffer, clamping the query range; the
                // state goes back into the store on either path so an error
                // never drops the tree.
                let synced = this.with_buffer_mut(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    syn.sync(buf).map_err(mlua::Error::external)?;
                    Ok(buf.len_bytes())
                });
                let len = match synced {
                    Ok(len) => len,
                    Err(e) => {
                        syntax::put(lua, this.id, syn);
                        return Err(e);
                    }
                };
                let (lo, hi) = {
                    let (a, b) = (from.min(len), to.unwrap_or(from).min(len));
                    (a.min(b), a.max(b))
                };
                let ancestors = opts
                    .and_then(|t| t.get::<Option<bool>>("ancestors").ok().flatten())
                    .unwrap_or(false);
                let result = if ancestors {
                    let list = lua.create_table()?;
                    for (i, node) in syn.ancestors_at(lo, hi).iter().enumerate() {
                        list.set(i + 1, node_table(lua, node)?)?;
                    }
                    Ok(mlua::Value::Table(list))
                } else {
                    match syn.node_at(lo, hi) {
                        Some(node) => Ok(mlua::Value::Table(node_table(lua, &node)?)),
                        None => Ok(mlua::Value::Nil),
                    }
                };
                syntax::put(lua, this.id, syn);
                result
            },
        );

        // Retained node handles (TS-4, docs/treesitter.org §7): the smallest
        // named node covering `[from, to]` (`to` defaults to `from`) as
        // version-stamped userdata. Unlike the plain tables above, a handle
        // survives the call — and raises `E_STALE` once the buffer advances
        // or the language is re-attached. `nil` when no language is attached.
        methods.add_method(
            "syntax_node",
            |lua, this, (from, to): (usize, Option<usize>)| {
                let Some(mut syn) = syntax::take(lua, this.id) else {
                    return Ok(None);
                };
                let synced = this.with_buffer_mut(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    syn.sync(buf).map_err(mlua::Error::external)?;
                    Ok((buf.len_bytes(), buf.version()))
                });
                let result = synced.map(|(len, version)| {
                    let (a, b) = (from.min(len), to.unwrap_or(from).min(len));
                    syn.path_at(a.min(b), a.max(b)).map(|path| {
                        crate::node::SyntaxNode::new(this.id, syn.epoch(), version, path)
                    })
                });
                syntax::put(lua, this.id, syn);
                result
            },
        );

        // The root node's handle — the structural toolbox's entry point when
        // no position is more natural. Same staleness contract as above.
        methods.add_method("syntax_root", |lua, this, ()| {
            let Some(mut syn) = syntax::take(lua, this.id) else {
                return Ok(None);
            };
            let synced = this.with_buffer_mut(lua, |buf| {
                syn.sync(buf).map_err(mlua::Error::external)?;
                Ok(buf.version())
            });
            let result = synced.map(|version| {
                Some(crate::node::SyntaxNode::new(
                    this.id,
                    syn.epoch(),
                    version,
                    Vec::new(),
                ))
            });
            syntax::put(lua, this.id, syn);
            result
        });

        // Run a query over the synced tree: bulk list of
        // `{ capture, kind, from, to }` tables in buffer order, one boundary
        // crossing (docs/treesitter.org §5). Compilation is cached per
        // (language, source). `{ from =, to = }` restricts to captures
        // intersecting the byte range. `nil` when no language is attached; a
        // malformed query raises (programmer error).
        methods.add_method(
            "syntax_captures",
            |lua, this, (source, opts): (String, Option<mlua::Table>)| {
                // Before the syntax state leaves the store: a malformed option
                // raises, and raising with the state in hand would drop it.
                let range = match &opts {
                    Some(t) => {
                        let from: Option<usize> = t.get("from")?;
                        let to: Option<usize> = t.get("to")?;
                        if from.is_none() && to.is_none() {
                            None
                        } else {
                            Some((from.unwrap_or(0), to.unwrap_or(usize::MAX)))
                        }
                    }
                    None => None,
                };
                let Some(mut syn) = syntax::take(lua, this.id) else {
                    return Ok(mlua::Value::Nil);
                };
                let query = match syntax::cached_query(lua, syn.language_name(), &source) {
                    Ok(query) => query,
                    Err(e) => {
                        syntax::put(lua, this.id, syn);
                        return Err(e);
                    }
                };
                // As in syntax_node_at: the state goes back into the store on
                // either path so an error never drops the tree.
                let captured = this.with_buffer_mut(lua, |buf| {
                    stale::check(lua, this.id, buf.version())?;
                    syn.sync(buf).map_err(mlua::Error::external)?;
                    syn.captures(&query, buf, range)
                        .map_err(mlua::Error::external)
                });
                syntax::put(lua, this.id, syn);
                let list = lua.create_table()?;
                for (i, capture) in captured?.iter().enumerate() {
                    let t = lua.create_table()?;
                    t.set("capture", capture.name)?;
                    t.set("kind", capture.kind)?;
                    t.set("from", capture.start)?;
                    t.set("to", capture.end)?;
                    list.set(i + 1, t)?;
                }
                Ok(mlua::Value::Table(list))
            },
        );

        // ── Search (docs/search.org §4) ──────────────────────────────────
        // Bulk results in one boundary crossing, like syntax_captures.
        // Pattern typos and capped replace sets are environmental
        // (`nil, { code, message }`); bad offsets and stale segments raise.

        methods.add_method("find_all", |lua, this, spec: mlua::Table| {
            let (spec, range) = parse_search_spec(&spec)?;
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                match buf.find_all(&spec, range) {
                    Ok(matches) => {
                        let list = lua.create_table()?;
                        for (i, r) in matches.ranges.iter().enumerate() {
                            let t = lua.create_table()?;
                            t.set("from", r.start)?;
                            t.set("to", r.end)?;
                            list.set(i + 1, t)?;
                        }
                        list.set("clipped", matches.clipped)?;
                        mlua::Value::Table(list).into_lua_multi(lua)
                    }
                    Err(e) => search_failure(lua, e),
                }
            })
        });

        methods.add_method("find", |lua, this, (spec, from): (mlua::Table, usize)| {
            let (spec, range) = parse_search_spec(&spec)?;
            if range.is_some() {
                return Err(mlua::Error::external(
                    "in_range is not supported by find (search from an offset instead)",
                ));
            }
            this.with_buffer(lua, |buf| {
                stale::check(lua, this.id, buf.version())?;
                match buf.find(&spec, from) {
                    Ok(Some(r)) => {
                        let t = lua.create_table()?;
                        t.set("from", r.start)?;
                        t.set("to", r.end)?;
                        mlua::Value::Table(t).into_lua_multi(lua)
                    }
                    Ok(None) => mlua::Value::Nil.into_lua_multi(lua),
                    Err(e) => search_failure(lua, e),
                }
            })
        });

        methods.add_method(
            "replace_all",
            |lua, this, (spec, replacement): (mlua::Table, String)| {
                let (spec, range) = parse_search_spec(&spec)?;
                let mut editor = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let version = editor
                    .buffer(this.id)
                    .ok_or_else(|| mlua::Error::external("buffer closed"))?
                    .version();
                stale::check(lua, this.id, version)?;
                // The batch is its own undo step (§8.1's transact) and never
                // joins a pending typing burst; holds still coalesce.
                match editor
                    .transact_buffer(this.id, |buf| buf.replace_all(&spec, &replacement, range))
                {
                    Ok(count) => {
                        let version = editor
                            .buffer(this.id)
                            .ok_or_else(|| mlua::Error::external("buffer closed"))?
                            .version();
                        stale::bless(lua, this.id, version);
                        count.into_lua_multi(lua)
                    }
                    Err(e) => search_failure(lua, e),
                }
            },
        );

        // ── Gather-async replace (docs/search.org §8.1, SR-7) ────────────
        // The over-threshold `replace_all` tier: stage compiles and
        // snapshots synchronously, the yielded `replace_gather` effect
        // builds the op batch on a worker, and commit applies it on the
        // resumed segment under a version guard. Only the opaque token
        // crosses into Lua.

        methods.add_method(
            "stage_replace",
            |lua, this, (spec, replacement): (mlua::Table, String)| {
                let (spec, range) = parse_search_spec(&spec)?;
                if range.is_some() {
                    return Err(mlua::Error::external(
                        "in_range is not supported by stage_replace \
                         (scoped replaces run synchronously)",
                    ));
                }
                // Compile here, on the main thread: a typo'd pattern reports
                // `nil, err` before anything parks (the SR-5 rule).
                let query = match SearchQuery::compile(&spec) {
                    Ok(query) => query,
                    Err(e) => return search_failure(lua, e),
                };
                // Snapshot under the editor borrow; stage after it drops.
                let (version, store) =
                    this.with_buffer(lua, |buf| Ok((buf.version(), buf.snapshot_store())))?;
                let token = replace_jobs::stage(lua, this.id, version, query, store, replacement)?;
                token.into_lua_multi(lua)
            },
        );

        methods.add_method("commit_replace", |lua, this, token: u64| {
            let Some(gathered) = replace_jobs::take_result(lua, token) else {
                return Err(mlua::Error::external(
                    "commit_replace: no gathered result for this token",
                ));
            };
            if gathered.buffer != this.id {
                return Err(mlua::Error::external(
                    "commit_replace: token belongs to another buffer",
                ));
            }
            let (ops, count) = match gathered.result {
                Ok(batch) => batch,
                Err(e) => return search_failure(lua, e),
            };
            let mut editor = lua
                .app_data_mut::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let live = editor
                .buffer(this.id)
                .ok_or_else(|| mlua::Error::external("buffer closed"))?
                .version();
            // A version race is not a failure: the ops are raw offsets into
            // a snapshot the buffer has moved past, and the caller re-gathers
            // from a fresh one (S-3 — no per-range remap).
            if live != gathered.version {
                let err = lua.create_table()?;
                err.set("code", "stale")?;
                err.set("message", "buffer changed while gathering")?;
                return (mlua::Value::Nil, mlua::Value::Table(err)).into_lua_multi(lua);
            }
            editor
                .transact_buffer(this.id, |buf| {
                    let applied = buf.apply(&ops)?;
                    if !applied.dropped.is_empty() {
                        log::error!(
                            "commit_replace dropped {} op(s) from a batch believed non-overlapping",
                            applied.dropped.len()
                        );
                    }
                    Ok(buf.version())
                })
                .map(|version| {
                    // The version guard is strictly stronger than the stale
                    // guard's check: passing it proves the command engaged
                    // with the buffer's current state.
                    stale::bless(lua, this.id, version);
                })
                .map_err(mlua::Error::external)?;
            count.into_lua_multi(lua)
        });
    }
}

/// Close buffer `id` and drop what the engine keeps for it elsewhere. Windows
/// that show it go on to something else first, while its views still say what
/// they were doing. An attached one is detached from its language server
/// (`didClose`), which still reads it. No app data may be borrowed.
pub(crate) fn close(lua: &mlua::Lua, id: BufferId) -> mlua::Result<()> {
    let is_open = lua
        .app_data_ref::<Editor>()
        .is_some_and(|editor| editor.buffer(id).is_some());
    if is_open {
        crate::view::leave_buffer(lua, id)?;
    }
    crate::lsp::buffer_closed(lua, id);
    crate::syntax_jobs::forget(lua, id);
    crate::decorations::remove(lua, id);
    crate::display::forget(lua, id);
    let mut editor = lua
        .app_data_mut::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    editor.close_buffer(id);
    Ok(())
}

/// Parse a search spec table (docs/search.org §2.1). A query-builder object
/// (`iota.query()`) carries its data under a `spec` field; a plain table is
/// the spec itself. Returns the spec plus the optional `in_range` execution
/// range.
pub(crate) fn parse_search_spec(t: &mlua::Table) -> mlua::Result<(SearchSpec, Option<ByteRange>)> {
    let t = match t.get::<Option<mlua::Table>>("spec")? {
        Some(inner) => inner,
        None => t.clone(),
    };
    let Some(pattern) = t.get::<Option<String>>("pattern")? else {
        return Err(mlua::Error::external(
            "search spec requires a `pattern` string",
        ));
    };
    if !matches!(t.get::<mlua::Value>("in_syntax_node")?, mlua::Value::Nil) {
        return Err(mlua::Error::external(
            "in_syntax_node is reserved but not implemented (docs/search.org §15)",
        ));
    }
    let range = match t.get::<Option<mlua::Table>>("in_range")? {
        Some(r) => {
            let from: usize = r.get("from")?;
            let to: usize = r.get("to")?;
            Some(from..to)
        }
        None => None,
    };
    Ok((
        SearchSpec {
            pattern,
            regex: t.get::<Option<bool>>("regex")?.unwrap_or(false),
            case_insensitive: t.get::<Option<bool>>("case_insensitive")?.unwrap_or(false),
            whole_word: t.get::<Option<bool>>("whole_word")?.unwrap_or(false),
            first_per_line: t.get::<Option<bool>>("first_per_line")?.unwrap_or(false),
            by_line: t.get::<Option<bool>>("by_line")?.unwrap_or(false),
        },
        range,
    ))
}

/// The `nil, { code, message }` environmental-failure return (DESIGN §9) for
/// search: a pattern that fails to compile is a user typo, and a capped set
/// refusing replace-all is a working guard, not a bug. Everything else is a
/// programmer error and raises.
pub(crate) fn search_failure(lua: &mlua::Lua, err: CoreError) -> mlua::Result<mlua::MultiValue> {
    let code = match &err {
        CoreError::InvalidPattern { .. } => "bad_pattern",
        CoreError::TooManyMatches { .. } => "too_many_matches",
        _ => return Err(mlua::Error::external(err)),
    };
    let table = lua.create_table()?;
    table.set("code", code)?;
    table.set("message", err.to_string())?;
    (mlua::Value::Nil, mlua::Value::Table(table)).into_lua_multi(lua)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use iota_core::buffer::DiskState;
    use iota_core::editor::Editor;

    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::test_support::{cmd, setup, view_text};

    /// Pump the dispatcher until every parked command has resumed.
    async fn drive_io(rt: &LuaRuntime, d: &mut Dispatcher) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while d.parked_count() > 0 {
            d.pump(rt.lua()).unwrap();
            if d.parked_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "io command never completed");
        }
    }

    /// `probe <path> [must]` reads `path` into the command's buffer and
    /// records what `apply_load` answered in `RESULT`, and what a second
    /// `apply_load` of the same token answered in `AGAIN`.
    const PROBE: &str = r#"
        iota.command.define("probe", function(ctx)
          local token = ctx.buffer:stage_read(ctx.args[1])
          coroutine.yield({ __effect = "io", token = token })
          local status, err = ctx.buffer:apply_load(token, { must_exist = ctx.args[2] == "must" })
          RESULT = status or (err.code .. ": " .. err.message)
          AGAIN = select(2, ctx.buffer:apply_load(token)).code
        end)
    "#;

    fn result(rt: &LuaRuntime) -> String {
        rt.eval("return RESULT").unwrap()
    }

    #[tokio::test]
    async fn apply_load_that_must_exist_refuses_a_missing_file_and_keeps_the_text() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(PROBE).unwrap();
        rt.exec("iota.buffers()[1]:insert(0, 'keep')").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gone = format!("{}/gone.txt", dir.path().display());

        cmd(&mut r, &rt, &mut d, v, "probe", &[&gone, "must"]);
        drive_io(&rt, &mut d).await;

        assert_eq!(result(&rt), format!("not_found: {gone} no longer exists"));
        assert_eq!(
            rt.eval::<String>("return AGAIN").unwrap(),
            "stale_token",
            "the refusal consumed the staged read"
        );
        assert_eq!(view_text(&rt, v), "keep");
        assert!(
            rt.eval::<bool>("return iota.buffers()[1]:file_path() == nil")
                .unwrap(),
            "the refused load did not adopt the path"
        );

        // Without the option a missing file is a new file, as an open's is.
        cmd(&mut r, &rt, &mut d, v, "probe", &[&gone]);
        drive_io(&rt, &mut d).await;
        assert_eq!(result(&rt), format!("\"{gone}\" [new file]"));
        assert_eq!(view_text(&rt, v), "");
    }

    /// A file loaded into the fresh scratch buffer becomes the base state:
    /// undo has nothing to take back, and does not empty the file.
    #[tokio::test]
    async fn a_load_into_a_fresh_buffer_is_the_base_state_not_an_undo_step() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(PROBE).unwrap();
        rt.exec("iota.command.define('probe-undo', function(ctx) ctx.view:undo() end)")
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "on disk\n").unwrap();

        cmd(&mut r, &rt, &mut d, v, "probe", &[&path]);
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "on disk\n");
        cmd(&mut r, &rt, &mut d, v, "probe-undo", &[]);
        assert_eq!(
            view_text(&rt, v),
            "on disk\n",
            "undo has nothing past the load"
        );
    }

    /// A load over a buffer with history stays one undo node (a reload's
    /// and a recovery's contract), so undo returns the previous text.
    #[tokio::test]
    async fn a_load_over_edited_text_stays_one_undo_step() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(PROBE).unwrap();
        rt.exec("iota.command.define('probe-undo', function(ctx) ctx.view:undo() end)")
            .unwrap();
        rt.exec("iota.buffers()[1]:insert(0, 'typed')").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "on disk\n").unwrap();

        cmd(&mut r, &rt, &mut d, v, "probe", &[&path]);
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "on disk\n");
        cmd(&mut r, &rt, &mut d, v, "probe-undo", &[]);
        assert_eq!(view_text(&rt, v), "typed");
    }

    #[tokio::test]
    async fn apply_load_that_must_exist_loads_an_existing_file() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(PROBE).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "on disk\n").unwrap();

        cmd(&mut r, &rt, &mut d, v, "probe", &[&path, "must"]);
        drive_io(&rt, &mut d).await;

        assert_eq!(result(&rt), format!("opened {path}"));
        assert_eq!(view_text(&rt, v), "on disk\n");
    }

    #[test]
    fn disk_state_names_the_buffers_state() {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text("x");
        let rt = LuaRuntime::new(editor).unwrap();
        let state = || {
            rt.eval::<String>("return iota.buffers()[1]:disk_state()")
                .unwrap()
        };
        assert_eq!(state(), "in_sync");

        for (set, name) in [
            (DiskState::Changed, "changed"),
            (DiskState::Removed, "removed"),
            (DiskState::InSync, "in_sync"),
        ] {
            rt.lua()
                .app_data_mut::<Editor>()
                .unwrap()
                .buffer_mut(id)
                .unwrap()
                .set_disk_state(set);
            assert_eq!(state(), name);
        }
    }
}
