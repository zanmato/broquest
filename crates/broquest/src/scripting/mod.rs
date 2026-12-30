//! JavaScript scripting module

mod completion;
mod editor;
mod engine;
mod globals;
mod lint;
mod member_path;
mod recipes;
mod variable_store;

pub(crate) use completion::ScriptContext;
pub use editor::*;
pub use engine::*;
pub(crate) use globals::script_globals;
pub use variable_store::*;
