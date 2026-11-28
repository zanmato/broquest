//! Lints scripts without running them.
//!
//! Scripts are parsed with oxc as classic scripts, the way rquickjs evaluates
//! them. Syntax errors are errors. A name that is neither declared in the
//! script nor a global of the runtime is a warning, since it throws a
//! ReferenceError when the script runs.

use std::collections::HashSet;
use std::sync::OnceLock;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_diagnostics::{OxcDiagnostic, Severity};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::UnaryOperator;
use tracing::error;

use super::completion::ScriptContext;
use super::engine::ScriptExecutionService;
use crate::domain::ScriptDialect;

/// A problem found in a script. Lines and columns are 0 based, and columns
/// count characters.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptDiagnostic {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub message: String,
    pub is_warning: bool,
}

/// Every problem in `script`, in source order.
pub fn lint_script(
    script: &str,
    context: ScriptContext,
    dialect: ScriptDialect,
) -> Vec<ScriptDiagnostic> {
    if script.trim().is_empty() {
        return Vec::new();
    }

    let lines = LineIndex::new(script);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, script, SourceType::script()).parse();
    let mut diagnostics: Vec<ScriptDiagnostic> = parsed
        .diagnostics
        .iter()
        .map(|d| lines.diagnostic(d))
        .collect();
    // After a syntax error the tree is partial, and names in the part that
    // was lost would show as undefined.
    if !diagnostics.is_empty() {
        return diagnostics;
    }

    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        // For the spans of undefined names.
        .with_build_nodes(true)
        .build(&parsed.program);
    diagnostics.extend(semantic.diagnostics.iter().map(|d| lines.diagnostic(d)));

    if let Some(globals) = known_globals(context, dialect) {
        let semantic = &semantic.semantic;
        let scoping = semantic.scoping();
        for (name, references) in scoping.root_unresolved_references() {
            if globals.contains(name.as_str()) {
                continue;
            }
            for &reference in references {
                let node = scoping.get_reference(reference).node_id();
                // `typeof name` is how scripts test for a global, and it
                // does not throw.
                if matches!(
                    semantic.nodes().parent_kind(node),
                    AstKind::UnaryExpression(e) if e.operator == UnaryOperator::Typeof
                ) {
                    continue;
                }
                let span = semantic.nodes().get_node(node).span();
                diagnostics.push(ScriptDiagnostic {
                    message: format!("`{name}` is not defined"),
                    is_warning: true,
                    ..lines.range(span)
                });
            }
        }
    }

    diagnostics.sort_by_key(|d| d.start);
    diagnostics
}

/// The globals scripts of `context` and `dialect` get, read once from a
/// runtime set up as for a real run. None when that runtime fails, so names
/// are not checked rather than all reported.
fn known_globals(
    context: ScriptContext,
    dialect: ScriptDialect,
) -> Option<&'static HashSet<String>> {
    static CACHE: [OnceLock<Option<HashSet<String>>>; 4] = [const { OnceLock::new() }; 4];
    let index = match (context, dialect) {
        (ScriptContext::PreRequest, ScriptDialect::Broquest) => 0,
        (ScriptContext::PostResponse, ScriptDialect::Broquest) => 1,
        (ScriptContext::PreRequest, ScriptDialect::JetBrains) => 2,
        (ScriptContext::PostResponse, ScriptDialect::JetBrains) => 3,
    };
    CACHE[index]
        .get_or_init(|| {
            ScriptExecutionService::new()
                .and_then(|service| service.global_names(context, dialect))
                .map(HashSet::from_iter)
                .inspect_err(|e| error!("Failed to read the script globals: {e}"))
                .ok()
        })
        .as_ref()
}

/// Turns byte offsets into lines and character columns.
struct LineIndex<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(text: &'a str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self { text, line_starts }
    }

    fn position(&self, offset: u32) -> (u32, u32) {
        let mut offset = (offset as usize).min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.line_starts.partition_point(|&start| start <= offset) - 1;
        let column = self.text[self.line_starts[line]..offset].chars().count();
        (line as u32, column as u32)
    }

    /// The range of `span`, at least one character wide so the editor has
    /// something to underline.
    fn range(&self, span: Span) -> ScriptDiagnostic {
        let start = self.position(span.start);
        let mut end = self.position(span.end);
        if end <= start {
            end = (start.0, start.1 + 1);
        }
        ScriptDiagnostic {
            start,
            end,
            message: String::new(),
            is_warning: false,
        }
    }

    fn diagnostic(&self, diagnostic: &OxcDiagnostic) -> ScriptDiagnostic {
        let span = diagnostic
            .labels
            .iter()
            .find(|label| label.primary())
            .or_else(|| diagnostic.labels.first())
            .map(|label| label.span())
            .unwrap_or_default();
        ScriptDiagnostic {
            message: diagnostic.message.to_string(),
            is_warning: diagnostic.severity != Severity::Error,
            ..self.range(span)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lint(script: &str) -> Vec<ScriptDiagnostic> {
        lint_script(script, ScriptContext::PreRequest, ScriptDialect::Broquest)
    }

    #[test]
    fn valid_script_has_no_diagnostics() {
        let script = r#"
            const token = bro.getEnvVar("token");
            req.headers["Authorization"] = `Bearer ${token}`;
            bru.setVar("id", crypto.randomUUID());
            const u = new URL(req.url);
            JSON.parse("{}");
        "#;
        assert_eq!(lint(script), vec![]);
    }

    #[test]
    fn syntax_error_is_an_error_at_its_position() {
        let diagnostics = lint("var a = 1;\nvar x = ;");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(!diagnostics[0].is_warning);
        assert_eq!(diagnostics[0].start, (1, 8));
    }

    #[test]
    fn redeclaration_is_an_error() {
        let diagnostics = lint("let a = 1;\nlet a = 2;");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(!diagnostics[0].is_warning);
    }

    #[test]
    fn unknown_names_are_warnings_at_each_use() {
        let diagnostics = lint("bro.setVar('a', tokn);\nfoo(tokn);");
        let messages: Vec<_> = diagnostics
            .iter()
            .map(|d| (d.start, d.message.as_str(), d.is_warning))
            .collect();
        assert_eq!(
            messages,
            vec![
                ((0, 16), "`tokn` is not defined", true),
                ((1, 0), "`foo` is not defined", true),
                ((1, 4), "`tokn` is not defined", true),
            ]
        );
    }

    #[test]
    fn globals_depend_on_context_and_dialect() {
        let pre = lint_script(
            "res.status",
            ScriptContext::PreRequest,
            ScriptDialect::Broquest,
        );
        assert_eq!(pre.len(), 1, "res is only there after the response");
        let post = lint_script(
            "res.status",
            ScriptContext::PostResponse,
            ScriptDialect::Broquest,
        );
        assert_eq!(post, vec![]);

        let script = "client.global.set('a', 1); console.log('a');";
        assert_eq!(
            lint_script(script, ScriptContext::PreRequest, ScriptDialect::JetBrains),
            vec![]
        );
        assert_eq!(
            lint_script(script, ScriptContext::PreRequest, ScriptDialect::Broquest).len(),
            2
        );
    }

    #[test]
    fn typeof_an_unknown_name_is_fine() {
        assert_eq!(lint("if (typeof foo === 'undefined') {}"), vec![]);
    }

    #[test]
    fn script_is_not_run() {
        // The old check ran the script, so this hung its thread.
        assert_eq!(lint("while (true) {}"), vec![]);
    }

    #[test]
    fn columns_count_characters() {
        let diagnostics = lint("const å = 'ö'; nope;");
        assert_eq!(diagnostics[0].start, (0, 15));
    }
}
