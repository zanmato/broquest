//! What scripts can name without declaring it, for the linter and for
//! completion. Read once per context and dialect from a runtime set up as for
//! a real run, so neither can drift from the engine.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use tracing::error;

use super::completion::ScriptContext;
use super::engine::ScriptExecutionService;
use crate::domain::ScriptDialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    /// A function, and how many parameters it declares.
    Function { arity: u32 },
    /// An object, whose own members are listed under its path.
    Object,
    /// Anything else, a getter included.
    Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalMember {
    pub name: String,
    pub kind: MemberKind,
}

#[derive(Debug, Clone, Default)]
pub struct ScriptGlobals {
    /// Every global, prototype chain included.
    pub names: HashSet<String>,
    /// The members of what broquest adds to a plain runtime, by dotted path
    /// such as `bro` or `client.global`. The added globals themselves are
    /// under "".
    pub members: HashMap<String, Vec<GlobalMember>>,
}

impl ScriptGlobals {
    /// The members of the value at `path`, empty when nothing is known
    /// about it.
    pub fn members_of(&self, path: &str) -> &[GlobalMember] {
        self.members.get(path).map_or(&[], Vec::as_slice)
    }
}

/// The globals of `context` and `dialect`. None when the runtime fails, so
/// callers check nothing rather than report everything.
pub fn script_globals(
    context: ScriptContext,
    dialect: ScriptDialect,
) -> Option<&'static ScriptGlobals> {
    static CACHE: [OnceLock<Option<ScriptGlobals>>; 4] = [const { OnceLock::new() }; 4];
    let index = match (context, dialect) {
        (ScriptContext::PreRequest, ScriptDialect::Broquest) => 0,
        (ScriptContext::PostResponse, ScriptDialect::Broquest) => 1,
        (ScriptContext::PreRequest, ScriptDialect::JetBrains) => 2,
        (ScriptContext::PostResponse, ScriptDialect::JetBrains) => 3,
    };
    CACHE[index]
        .get_or_init(|| {
            ScriptExecutionService::new()
                .and_then(|service| service.script_globals(context, dialect))
                .inspect_err(|e| error!("Failed to read the script globals: {e}"))
                .ok()
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globals(context: ScriptContext, dialect: ScriptDialect) -> &'static ScriptGlobals {
        script_globals(context, dialect).expect("read the globals")
    }

    fn names(members: &[GlobalMember]) -> Vec<&str> {
        members.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn host_objects_and_their_members_are_listed() {
        let pre = globals(ScriptContext::PreRequest, ScriptDialect::Broquest);
        let roots = names(pre.members_of(""));
        assert!(
            roots.contains(&"bro") && roots.contains(&"req"),
            "{roots:?}"
        );
        assert!(
            !roots.contains(&"res"),
            "res is only there after the response"
        );
        assert!(!roots.contains(&"JSON"), "builtins are left out");

        let bro = pre.members_of("bro");
        let set_env_var = bro.iter().find(|m| m.name == "setEnvVar");
        assert_eq!(
            set_env_var.map(|m| m.kind),
            Some(MemberKind::Function { arity: 2 })
        );
        assert!(names(pre.members_of("req")).contains(&"url"));

        let post = globals(ScriptContext::PostResponse, ScriptDialect::Broquest);
        assert!(names(post.members_of("res")).contains(&"status"));
    }

    #[test]
    fn nested_objects_are_listed_by_path() {
        let jetbrains = globals(ScriptContext::PreRequest, ScriptDialect::JetBrains);
        assert!(names(jetbrains.members_of("client.global")).contains(&"set"));
        assert!(names(jetbrains.members_of("request.headers")).contains(&"findByName"));
    }

    #[test]
    fn getters_are_values() {
        let jetbrains = globals(ScriptContext::PreRequest, ScriptDialect::JetBrains);
        let uuid = jetbrains.members_of("").iter().find(|m| m.name == "$uuid");
        assert_eq!(uuid.map(|m| m.kind), Some(MemberKind::Value));
    }
}
