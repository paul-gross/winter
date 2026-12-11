//! The dashboard's key seam: the name of an action a screen performs.

/// The name of an action of the keymap's action registry, such as `workspace.refresh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ActionId(pub &'static str);
