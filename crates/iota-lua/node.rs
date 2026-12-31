//! Retained syntax-node handles (docs/treesitter.org §7, TS-4).
//!
//! A handle is a re-derivation recipe, `(buffer, epoch, version, path)`, and
//! not a live tree node (N-1). Every method re-checks the recipe against the
//! buffer's current state and raises `E_STALE` when the text advanced or the
//! language was detached/re-attached (N-2/N-3): a stale handle is re-fetched
//! via `buffer:syntax_node`, never patched. Yield demotion needs no extra
//! handling: a handle captured before a park goes stale exactly when a raw
//! offset would.

use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_treesitter::{NodePath, Syntax};
use mlua::{Lua, UserData};

use crate::syntax;

#[derive(Debug, Clone)]
pub struct SyntaxNode {
    buffer: BufferId,
    epoch: u64,
    version: u64,
    path: NodePath,
}

impl SyntaxNode {
    pub(crate) fn new(buffer: BufferId, epoch: u64, version: u64, path: NodePath) -> Self {
        Self {
            buffer,
            epoch,
            version,
            path,
        }
    }

    /// A sibling handle under the same validity stamp.
    fn at(&self, path: NodePath) -> Self {
        Self::new(self.buffer, self.epoch, self.version, path)
    }
}

/// Check the handle's stamp and run `f` against the (unsynced: a matching
/// version proves it current) syntax state. The state is taken from and
/// returned to the store around `f` so its borrow never overlaps the
/// `Editor` borrow used for the version read.
fn with_syntax<T>(
    lua: &Lua,
    this: &SyntaxNode,
    f: impl FnOnce(&Syntax) -> mlua::Result<T>,
) -> mlua::Result<T> {
    let current = {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buf = editor
            .buffer(this.buffer)
            .ok_or_else(|| mlua::Error::external("buffer closed"))?;
        buf.version()
    };
    let Some(syn) = syntax::take(lua, this.buffer) else {
        return Err(mlua::Error::external(
            "E_STALE: syntax node's language was detached; \
             re-fetch via buffer:syntax_node",
        ));
    };
    let result = if syn.epoch() != this.epoch || current != this.version {
        Err(mlua::Error::external(format!(
            "E_STALE: syntax node is from buffer version {} (current {}); \
             the tree was rebuilt or the text edited — re-fetch via \
             buffer:syntax_node",
            this.version, current
        )))
    } else {
        f(&syn)
    };
    syntax::put(lua, this.buffer, syn);
    result
}

/// Resolve this handle's own node. A path that fails to resolve under a
/// matching stamp is a logic error, not staleness.
fn resolve(syn: &Syntax, path: &[usize]) -> mlua::Result<iota_treesitter::NodeInfo> {
    syn.node_at_path(path)
        .ok_or_else(|| mlua::Error::external("syntax node path failed to resolve (bug)"))
}

impl UserData for SyntaxNode {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("kind", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(resolve(syn, &this.path)?.kind.to_owned())
            })
        });

        methods.add_method("range", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                let node = resolve(syn, &this.path)?;
                Ok((node.start, node.end))
            })
        });

        methods.add_method("parent", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(syn.parent_path(&this.path).map(|p| this.at(p)))
            })
        });

        // Named children, 1-based; `nil` past the ends.
        methods.add_method("child", |lua, this, i: usize| {
            with_syntax(lua, this, |syn| {
                let children = syn.named_child_indices(&this.path).ok_or_else(|| {
                    mlua::Error::external("syntax node path failed to resolve (bug)")
                })?;
                Ok(i.checked_sub(1).and_then(|i| children.get(i)).map(|&idx| {
                    let mut p = this.path.clone();
                    p.push(idx);
                    this.at(p)
                }))
            })
        });

        methods.add_method("child_count", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(syn
                    .named_child_indices(&this.path)
                    .map(|c| c.len())
                    .unwrap_or(0))
            })
        });

        // All named children in one crossing (DESIGN §9 bulk results).
        methods.add_method("children", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(syn
                    .named_child_indices(&this.path)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|idx| {
                        let mut p = this.path.clone();
                        p.push(idx);
                        this.at(p)
                    })
                    .collect::<Vec<_>>())
            })
        });

        methods.add_method("next_sibling", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(syn.sibling_path(&this.path, true).map(|p| this.at(p)))
            })
        });

        methods.add_method("prev_sibling", |lua, this, ()| {
            with_syntax(lua, this, |syn| {
                Ok(syn.sibling_path(&this.path, false).map(|p| this.at(p)))
            })
        });

        // The first child filling grammar field `name` (it may be unnamed:
        // field identity takes precedence over namedness, N-4); `nil` when
        // absent.
        methods.add_method("field", |lua, this, name: String| {
            with_syntax(lua, this, |syn| {
                Ok(syn.field_path(&this.path, &name).map(|p| this.at(p)))
            })
        });
    }
}
