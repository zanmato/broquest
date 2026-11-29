//! Completion for script editors.
//!
//! Members come from the runtime itself (see [`super::globals`]), so they are
//! exactly what a script of the editor's context and dialect can reach.
//! [`super::member_path`] tells what a `.` is made on, also through a
//! variable holding a global value. [`DOCS`] adds a signature and a line of
//! documentation to the members worth one.

use std::cell::Cell;
use std::rc::Rc;

use anyhow::Result;
use gpui::{App, AppContext, Task, Window};
use gpui_kit::component::{RopeExt, input::CompletionProvider};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    Documentation, InsertTextFormat, Range, TextEdit,
};
use ropey::Rope;

use super::globals::{GlobalMember, MemberKind, script_globals};
use super::member_path::{MemberTarget, is_code, is_identifier, member_target, word_start};
use crate::domain::ScriptDialect;

/// When a script runs, which decides the globals it has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScriptContext {
    /// Before the request is sent, with `req` and `bro`.
    PreRequest,
    /// After the response arrives, with `res` as well.
    PostResponse,
}

/// Completion provider for script editors
pub struct ScriptCompletionProvider {
    context: ScriptContext,
    /// Shared with the editor, which learns the dialect when a request loads.
    dialect: Rc<Cell<ScriptDialect>>,
}

impl ScriptCompletionProvider {
    pub fn new(context: ScriptContext, dialect: Rc<Cell<ScriptDialect>>) -> Rc<Self> {
        Rc::new(Self { context, dialect })
    }
}

impl CompletionProvider for ScriptCompletionProvider {
    fn completions(
        &self,
        rope: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let text = rope.to_string();
        let offset = offset.min(text.len());
        let start = word_start(&text, offset);
        let range = Range::new(
            rope.offset_to_position(start),
            rope.offset_to_position(offset),
        );
        let (context, dialect) = (self.context, self.dialect.get());
        cx.background_spawn(async move {
            Ok(CompletionResponse::Array(completion_items(
                &text, offset, range, context, dialect,
            )))
        })
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _: &mut App) -> bool {
        // `.` opens the member list and identifier characters narrow it. A
        // deletion arrives as empty text and never opens the list.
        new_text == "." || (!new_text.is_empty() && new_text.chars().all(is_identifier))
    }
}

/// The items for the cursor at byte `offset` of `text`, replacing `range`.
fn completion_items(
    text: &str,
    offset: usize,
    range: Range,
    context: ScriptContext,
    dialect: ScriptDialect,
) -> Vec<CompletionItem> {
    let Some(globals) = script_globals(context, dialect) else {
        return Vec::new();
    };
    let start = word_start(text, offset);
    let word = &text[start..offset];
    let before = &text[..start];

    let path = if before.ends_with('.') {
        match member_target(text, offset) {
            MemberTarget::Path(path) => path,
            MemberTarget::Unknown => return Vec::new(),
            MemberTarget::Unparsed => match dotted_path_before(before) {
                Some(path) => path,
                None => return Vec::new(),
            },
        }
    } else {
        // A global is offered once a word is started, in code, where the word
        // is not a name being declared.
        if word.is_empty() || !is_code(text, start) || declares_name(before) {
            return Vec::new();
        }
        String::new()
    };

    let lowercase = word.to_lowercase();
    let mut members: Vec<&GlobalMember> = globals
        .members_of(&path)
        .iter()
        .filter(|member| member.name.to_lowercase().starts_with(&lowercase))
        .collect();
    members.sort_by_cached_key(|member| member.name.to_lowercase());
    members
        .into_iter()
        .map(|member| item(&path, member, range))
        .collect()
}

fn item(path: &str, member: &GlobalMember, range: Range) -> CompletionItem {
    let doc = doc_for(path, &member.name);
    let (kind, new_text, format) = match member.kind {
        // The caret goes between the parentheses when there is something to
        // pass, and after them when not.
        MemberKind::Function { arity } => (
            if path.is_empty() {
                CompletionItemKind::FUNCTION
            } else {
                CompletionItemKind::METHOD
            },
            format!("{}({})", member.name, if arity > 0 { "$1" } else { "" }),
            Some(InsertTextFormat::SNIPPET),
        ),
        MemberKind::Object if path.is_empty() => {
            (CompletionItemKind::MODULE, member.name.clone(), None)
        }
        MemberKind::Object => (CompletionItemKind::FIELD, member.name.clone(), None),
        MemberKind::Value if path.is_empty() => {
            (CompletionItemKind::VARIABLE, member.name.clone(), None)
        }
        MemberKind::Value => (CompletionItemKind::PROPERTY, member.name.clone(), None),
    };
    CompletionItem {
        label: member.name.clone(),
        kind: Some(kind),
        detail: doc.map(|doc| doc.detail.to_string()),
        documentation: doc.map(|doc| Documentation::String(doc.text.to_string())),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, new_text))),
        insert_text_format: format,
        ..Default::default()
    }
}

/// `a.b.c` when `before` ends in `a.b.c.`, for a script oxc cannot parse.
fn dotted_path_before(before: &str) -> Option<String> {
    let path = before.strip_suffix('.')?;
    let start = path
        .rfind(|c: char| !(is_identifier(c) || c == '.'))
        .map_or(0, |index| index + 1);
    let path = &path[start..];
    let valid = !path.is_empty()
        && path.split('.').all(|segment| {
            segment
                .chars()
                .next()
                .is_some_and(|c| !c.is_ascii_digit() && is_identifier(c))
        });
    valid.then(|| path.to_string())
}

/// Whether the word after `before` is the name a declaration introduces.
fn declares_name(before: &str) -> bool {
    let trimmed = before.trim_end();
    if trimmed.len() == before.len() {
        return false;
    }
    let keyword_start = trimmed
        .rfind(|c: char| !is_identifier(c))
        .map_or(0, |index| index + 1);
    matches!(
        &trimmed[keyword_start..],
        "const" | "let" | "var" | "function" | "class"
    )
}

/// A signature and a line of documentation.
struct Doc {
    path: &'static str,
    name: &'static str,
    detail: &'static str,
    text: &'static str,
}

const fn doc(
    path: &'static str,
    name: &'static str,
    detail: &'static str,
    text: &'static str,
) -> Doc {
    Doc {
        path,
        name,
        detail,
        text,
    }
}

fn doc_for(path: &str, name: &str) -> Option<&'static Doc> {
    // `bru` is `bro` under Bruno's name.
    let path = match path.strip_prefix("bru") {
        Some(rest) if rest.is_empty() || rest.starts_with('.') => format!("bro{rest}"),
        _ => path.to_string(),
    };
    DOCS.iter().find(|doc| doc.path == path && doc.name == name)
}

/// Every entry names a member the runtime has, which a test checks.
const DOCS: &[Doc] = &[
    // Globals
    doc(
        "",
        "bro",
        "object",
        "Variables, environment and notifications",
    ),
    doc("", "bru", "object", "Bruno's name for `bro`"),
    doc(
        "",
        "req",
        "object",
        "The request about to be sent, which the script may change",
    ),
    doc("", "res", "object", "The response"),
    doc(
        "",
        "test",
        "(name: string, fn: () => void) => void",
        "Runs a test and records whether it passed",
    ),
    doc(
        "",
        "expect",
        "(value: any) => Assertion",
        "Starts an assertion, as in `expect(res.status).to.equal(200)`",
    ),
    doc("", "client", "object", "The JetBrains HTTP Client API"),
    doc(
        "",
        "request",
        "object",
        "The request, in the JetBrains HTTP Client API",
    ),
    doc(
        "",
        "response",
        "object",
        "The response, in the JetBrains HTTP Client API",
    ),
    // bro
    doc(
        "bro",
        "getEnvVar",
        "(name: string) => string | undefined",
        "Gets an environment variable",
    ),
    doc(
        "bro",
        "setEnvVar",
        "(name: string, value: string) => void",
        "Sets an environment variable",
    ),
    doc(
        "bro",
        "hasEnvVar",
        "(name: string) => boolean",
        "Whether an environment variable is set",
    ),
    doc(
        "bro",
        "deleteEnvVar",
        "(name: string) => void",
        "Removes an environment variable",
    ),
    doc(
        "bro",
        "getAllEnvVars",
        "() => object",
        "Every environment variable, by name",
    ),
    doc(
        "bro",
        "getVar",
        "(name: string) => any",
        "Gets a runtime variable, which lasts until the app quits",
    ),
    doc(
        "bro",
        "setVar",
        "(name: string, value: any) => void",
        "Sets a runtime variable, which lasts until the app quits",
    ),
    doc(
        "bro",
        "hasVar",
        "(name: string) => boolean",
        "Whether a runtime variable is set",
    ),
    doc(
        "bro",
        "deleteVar",
        "(name: string) => void",
        "Removes a runtime variable",
    ),
    doc(
        "bro",
        "getAllVars",
        "() => object",
        "Every runtime variable, by name",
    ),
    doc(
        "bro",
        "getCollectionVar",
        "(name: string) => any",
        "Gets a variable declared on the collection",
    ),
    doc(
        "bro",
        "hasCollectionVar",
        "(name: string) => boolean",
        "Whether the collection declares a variable",
    ),
    doc(
        "bro",
        "getRequestVar",
        "(name: string) => any",
        "Gets a variable declared on the request",
    ),
    doc(
        "bro",
        "hasRequestVar",
        "(name: string) => boolean",
        "Whether the request declares a variable",
    ),
    doc(
        "bro",
        "getFolderVar",
        "(name: string) => undefined",
        "Always undefined, as folders have no variables",
    ),
    doc(
        "bro",
        "hasFolderVar",
        "(name: string) => false",
        "Always false, as folders have no variables",
    ),
    doc(
        "bro",
        "interpolate",
        "(text: string) => string",
        "Replaces each `{{name}}` in the text with its variable",
    ),
    doc(
        "bro",
        "resetOAuth2Token",
        "() => void",
        "Forgets the request's OAuth2 token, so the next send fetches a new one",
    ),
    doc(
        "bro",
        "notify",
        "(message: string, type?: 'info' | 'success' | 'warning' | 'error') => void",
        "Shows a toast in the app when the request finishes",
    ),
    // req
    doc(
        "req",
        "method",
        "string",
        "HTTP method, such as GET or POST",
    ),
    doc("req", "url", "string", "Request URL"),
    doc("req", "name", "string", "The request's name"),
    doc("req", "headers", "object", "HTTP headers, by name"),
    doc("req", "query", "object", "Query parameters, by name"),
    doc("req", "body", "string", "Request body"),
    doc("req", "getUrl", "() => string", "Request URL"),
    doc(
        "req",
        "setUrl",
        "(url: string) => void",
        "Changes the request URL",
    ),
    doc("req", "getMethod", "() => string", "HTTP method"),
    doc(
        "req",
        "setMethod",
        "(method: string) => void",
        "Changes the HTTP method",
    ),
    doc("req", "getName", "() => string", "The request's name"),
    doc(
        "req",
        "getBody",
        "(options?: { raw: boolean }) => any",
        "The body, parsed as JSON when it is JSON unless `raw` is set",
    ),
    doc(
        "req",
        "setBody",
        "(body: any) => void",
        "Replaces the body, as JSON unless it is a string",
    ),
    doc("req", "getHeaders", "() => object", "HTTP headers, by name"),
    doc(
        "req",
        "getHeader",
        "(name: string) => string | undefined",
        "A header, by name in any case",
    ),
    doc(
        "req",
        "setHeader",
        "(name: string, value: string) => void",
        "Sets a header",
    ),
    doc(
        "req",
        "setHeaders",
        "(headers: object) => void",
        "Sets each header in the object",
    ),
    doc(
        "req",
        "deleteHeader",
        "(name: string) => void",
        "Removes a header",
    ),
    doc(
        "req",
        "deleteHeaders",
        "(names: string[]) => void",
        "Removes each named header",
    ),
    // res
    doc("res", "status", "number", "HTTP status code"),
    doc("res", "statusText", "string", "HTTP status text"),
    doc("res", "headers", "object", "Response headers, by name"),
    doc(
        "res",
        "body",
        "string | object",
        "Response body, parsed when it is JSON",
    ),
    doc(
        "res",
        "latency",
        "number",
        "How long the request took, in milliseconds",
    ),
    doc(
        "res",
        "responseTime",
        "number",
        "How long the request took, in milliseconds",
    ),
    doc("res", "size", "number", "Body size in bytes"),
    doc("res", "url", "string", "Final URL, after redirects"),
    doc("res", "getStatus", "() => number", "HTTP status code"),
    doc("res", "getStatusText", "() => string", "HTTP status text"),
    doc(
        "res",
        "getHeaders",
        "() => object",
        "Response headers, by name",
    ),
    doc(
        "res",
        "getHeader",
        "(name: string) => string | undefined",
        "A header, by name in any case",
    ),
    doc("res", "getBody", "() => any", "Response body"),
    doc(
        "res",
        "setBody",
        "(body: any) => void",
        "Replaces the body later scripts and tests see",
    ),
    doc(
        "res",
        "getResponseTime",
        "() => number",
        "How long the request took, in milliseconds",
    ),
    doc(
        "res",
        "getUrl",
        "() => string",
        "Final URL, after redirects",
    ),
    doc(
        "res",
        "getSize",
        "() => { body: number, headers: number, total: number }",
        "Body size in bytes",
    ),
    // JetBrains
    doc(
        "client",
        "global",
        "object",
        "Variables kept between requests",
    ),
    doc(
        "client",
        "test",
        "(name: string, fn: () => void) => void",
        "Runs a test and records whether it passed",
    ),
    doc(
        "client",
        "assert",
        "(condition: boolean, message?: string) => void",
        "Fails the test when the condition is false",
    ),
    doc(
        "client",
        "log",
        "(...values: any[]) => void",
        "Writes to the script log",
    ),
    doc(
        "client.global",
        "set",
        "(name: string, value: any) => void",
        "Sets a variable kept between requests",
    ),
    doc(
        "client.global",
        "get",
        "(name: string) => any",
        "Gets a variable kept between requests",
    ),
    doc(
        "client.global",
        "isEmpty",
        "() => boolean",
        "Whether no variables are set",
    ),
    doc(
        "client.global",
        "clear",
        "(name: string) => void",
        "Removes a variable",
    ),
    doc(
        "client.global",
        "clearAll",
        "() => void",
        "Removes every variable",
    ),
    doc(
        "request.headers",
        "findByName",
        "(name: string) => Header | null",
        "A header, by name in any case",
    ),
    doc(
        "request.variables",
        "set",
        "(name: string, value: string) => void",
        "Sets a variable for this request",
    ),
    doc(
        "request.environment",
        "get",
        "(name: string) => string",
        "Gets an environment variable",
    ),
    doc("response", "status", "number", "HTTP status code"),
    doc(
        "response",
        "body",
        "string | object",
        "Response body, parsed when it is JSON",
    ),
    doc(
        "response.headers",
        "valueOf",
        "(name: string) => string | null",
        "The first value of a header",
    ),
    doc(
        "response.headers",
        "valuesOf",
        "(name: string) => string[]",
        "Every value of a header",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Position;

    fn labels(text: &str, context: ScriptContext, dialect: ScriptDialect) -> Vec<String> {
        let range = Range::new(Position::new(0, 0), Position::new(0, 0));
        completion_items(text, text.len(), range, context, dialect)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    fn broquest(text: &str) -> Vec<String> {
        labels(text, ScriptContext::PreRequest, ScriptDialect::Broquest)
    }

    #[test]
    fn every_documented_member_exists() {
        for doc in DOCS {
            let found = [ScriptContext::PreRequest, ScriptContext::PostResponse]
                .into_iter()
                .flat_map(|context| {
                    [ScriptDialect::Broquest, ScriptDialect::JetBrains]
                        .into_iter()
                        .filter_map(move |dialect| script_globals(context, dialect))
                })
                .any(|globals| {
                    globals
                        .members_of(doc.path)
                        .iter()
                        .any(|member| member.name == doc.name)
                });
            assert!(found, "{}.{} is not in the runtime", doc.path, doc.name);
        }
    }

    #[test]
    fn members_are_filtered_by_what_is_typed() {
        assert_eq!(broquest("bro.setE"), vec!["setEnvVar".to_string()],);
        assert!(broquest("bro.").contains(&"interpolate".to_string()));
        assert_eq!(broquest("bru.inter"), vec!["interpolate".to_string()]);
        assert_eq!(broquest("bro.SETE"), vec!["setEnvVar".to_string()]);
    }

    #[test]
    fn members_depend_on_context_and_dialect() {
        assert!(broquest("res.").is_empty());
        let post = labels(
            "res.st",
            ScriptContext::PostResponse,
            ScriptDialect::Broquest,
        );
        assert_eq!(post, vec!["status".to_string(), "statusText".to_string()]);
        assert!(broquest("client.").is_empty());
        let jetbrains = labels(
            "const g = client.global;\ng.",
            ScriptContext::PreRequest,
            ScriptDialect::JetBrains,
        );
        assert!(jetbrains.contains(&"set".to_string()), "{jetbrains:?}");
    }

    #[test]
    fn globals_are_offered_for_a_started_word() {
        assert!(broquest("br").contains(&"bro".to_string()));
        assert!(broquest("").is_empty());
        assert!(broquest("const br").is_empty());
        assert!(broquest("// br").is_empty());
        assert!(broquest("'br").is_empty());
    }

    #[test]
    fn a_script_that_does_not_parse_still_completes() {
        assert_eq!(
            broquest("const = ;\nbro.setE"),
            vec!["setEnvVar".to_string()]
        );
    }

    #[test]
    fn methods_are_snippets_with_the_caret_inside_when_they_take_arguments() {
        let range = Range::new(Position::new(0, 0), Position::new(0, 0));
        let items = completion_items(
            "bro.",
            4,
            range,
            ScriptContext::PreRequest,
            ScriptDialect::Broquest,
        );
        let edit = |label: &str| {
            let item = items.iter().find(|item| item.label == label).expect(label);
            assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
            match &item.text_edit {
                Some(CompletionTextEdit::Edit(edit)) => edit.new_text.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(edit("setEnvVar"), "setEnvVar($1)");
        assert_eq!(edit("resetOAuth2Token"), "resetOAuth2Token()");
    }

    #[test]
    fn dotted_path_is_read_back_from_the_dot() {
        assert_eq!(
            dotted_path_before("x = client.global."),
            Some("client.global".into())
        );
        assert_eq!(dotted_path_before("f()."), None);
        assert_eq!(dotted_path_before("1."), None);
    }
}
