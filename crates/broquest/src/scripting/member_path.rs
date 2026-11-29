//! What a member access at the cursor is made on, as a dotted path from a
//! global such as `client.global`, so the editor can offer its members.
//!
//! The script is parsed with oxc, with the identifier under the cursor
//! replaced by a placeholder, since `bro.` alone does not parse. A variable is
//! followed to its initializer when it is never assigned again, so
//! `const g = client.global` makes `g.` the same as `client.global.`.

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{BindingPattern, Expression};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::SourceType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberTarget {
    /// The access is made on the global value at this path.
    Path(String),
    /// The cursor is not after a member access on a global value, or not
    /// after a member access at all.
    Unknown,
    /// The script does not parse far enough to tell.
    Unparsed,
}

const PLACEHOLDER: &str = "__broquest_member__";

/// Variables initialized from variables are followed this far, which also ends
/// a declaration that refers to itself.
const MAX_DEPTH: usize = 16;

/// What the member access whose property holds byte `offset` of `source` is
/// made on.
pub fn member_target(source: &str, offset: usize) -> MemberTarget {
    let offset = char_boundary(source, offset);
    let word_start = word_start(source, offset);
    let prefix = &source[..word_start];
    if !prefix.ends_with('.') {
        return MemberTarget::Unknown;
    }
    // A `.` in a comment or a string is no member access.
    let Some(open) = open_brackets(prefix) else {
        return MemberTarget::Unknown;
    };
    let word_end = source[offset..]
        .find(|c: char| !is_identifier(c))
        .map_or(source.len(), |index| offset + index);

    match resolve(
        &format!("{prefix}{PLACEHOLDER}{}", &source[word_end..]),
        word_start,
    ) {
        Resolution::Found(target) => return target,
        Resolution::Missing {
            parsed_cleanly: true,
        } => return MemberTarget::Unknown,
        Resolution::Missing { .. } => {}
    }
    // oxc stops at the first syntax error, and while a script is typed that
    // is usually a bracket the cursor sits inside. The text up to the cursor,
    // with those brackets closed, holds everything the access depends on.
    for statement_ends in [false, true] {
        let closed = format!("{prefix}{PLACEHOLDER}{}", closers(&open, statement_ends));
        if let Resolution::Found(target) = resolve(&closed, word_start) {
            return target;
        }
    }
    MemberTarget::Unparsed
}

/// Whether byte `offset` of `source` is in code, not in a comment, a string
/// or the text of a template.
pub fn is_code(source: &str, offset: usize) -> bool {
    open_brackets(&source[..char_boundary(source, offset)]).is_some()
}

/// Where the identifier that ends at byte `offset` of `source` starts.
pub fn word_start(source: &str, offset: usize) -> usize {
    source[..offset]
        .rfind(|c: char| !is_identifier(c))
        .map_or(0, |index| index + 1)
}

pub fn is_identifier(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

fn char_boundary(source: &str, offset: usize) -> usize {
    let mut offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

enum Resolution {
    Found(MemberTarget),
    Missing { parsed_cleanly: bool },
}

/// Parses `source` and finds the member access whose property starts at
/// `property_start`.
fn resolve(source: &str, property_start: usize) -> Resolution {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::script()).parse();
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let semantic = &built.semantic;

    let access = semantic.nodes().iter().find_map(|node| match node.kind() {
        AstKind::StaticMemberExpression(expression)
            if expression.property.span.start as usize == property_start =>
        {
            Some(expression)
        }
        _ => None,
    });
    match access {
        Some(expression) => Resolution::Found(match path_of(&expression.object, semantic, 0) {
            Some(path) => MemberTarget::Path(path),
            None => MemberTarget::Unknown,
        }),
        None => Resolution::Missing {
            parsed_cleanly: parsed.diagnostics.is_empty(),
        },
    }
}

/// The dotted path from a global that `expression` reads, when it reads one.
fn path_of(expression: &Expression, semantic: &Semantic, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    match expression.without_parentheses() {
        Expression::Identifier(identifier) => {
            let scoping = semantic.scoping();
            let reference = scoping.get_reference(identifier.reference_id.get()?);
            let Some(symbol) = reference.symbol_id() else {
                return Some(identifier.name.to_string());
            };
            // A variable assigned again may hold anything by the time the
            // member is read.
            if scoping.symbol_is_mutated(symbol) {
                return None;
            }
            let AstKind::VariableDeclarator(declarator) = semantic
                .nodes()
                .get_node(scoping.symbol_declaration(symbol))
                .kind()
            else {
                return None;
            };
            let BindingPattern::BindingIdentifier(binding) = &declarator.id else {
                return None;
            };
            if binding.symbol_id.get() != Some(symbol) {
                return None;
            }
            path_of(declarator.init.as_ref()?, semantic, depth + 1)
        }
        Expression::StaticMemberExpression(member) => Some(format!(
            "{}.{}",
            path_of(&member.object, semantic, depth + 1)?,
            member.property.name
        )),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Parenthesis,
    Square,
    Brace,
    /// `${` in a template literal.
    Substitution,
}

/// The brackets still open at the end of `text`, innermost last, or None when
/// the text ends inside a comment, a string or the text of a template.
/// Regular expression literals are not told from division, as scripts rarely
/// hold one with a bracket or quote in it before the cursor.
fn open_brackets(text: &str) -> Option<Vec<Bracket>> {
    let mut open = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '/' if characters.peek() == Some(&'/') => {
                characters.find(|&next| next == '\n')?;
            }
            '/' if characters.peek() == Some(&'*') => {
                characters.next();
                let mut previous = ' ';
                characters.find(|&next| {
                    let ends = previous == '*' && next == '/';
                    previous = next;
                    ends
                })?;
            }
            '\'' | '"' => loop {
                match characters.next()? {
                    '\\' => {
                        characters.next()?;
                    }
                    next if next == character => break,
                    _ => {}
                }
            },
            '`' => {
                if template_text(&mut characters)? {
                    open.push(Bracket::Substitution);
                }
            }
            '(' => open.push(Bracket::Parenthesis),
            '[' => open.push(Bracket::Square),
            '{' => open.push(Bracket::Brace),
            ')' | ']' | '}' => {
                let closed = match character {
                    ')' => Bracket::Parenthesis,
                    ']' => Bracket::Square,
                    _ if open.last() == Some(&Bracket::Substitution) => Bracket::Substitution,
                    _ => Bracket::Brace,
                };
                if open.last() == Some(&closed) {
                    open.pop();
                }
                if closed == Bracket::Substitution && template_text(&mut characters)? {
                    open.push(Bracket::Substitution);
                }
            }
            _ => {}
        }
    }
    Some(open)
}

/// Reads the text of a template up to its end, true when it stopped at a
/// `${` instead. None when the text runs out first.
fn template_text(characters: &mut std::iter::Peekable<std::str::Chars>) -> Option<bool> {
    loop {
        match characters.next()? {
            '\\' => {
                characters.next()?;
            }
            '`' => return Some(false),
            '$' if characters.peek() == Some(&'{') => {
                characters.next();
                return Some(true);
            }
            _ => {}
        }
    }
}

/// What closes `open`. With `statement_ends`, a `;` ends the statement before
/// each closing brace and at the end, which an `if (` or an unfinished
/// statement in a block needs but an object literal does not take.
fn closers(open: &[Bracket], statement_ends: bool) -> String {
    let mut text = String::new();
    for bracket in open.iter().rev() {
        if statement_ends && *bracket == Bracket::Brace {
            text.push(';');
        }
        text.push_str(match bracket {
            Bracket::Parenthesis => ")",
            Bracket::Square => "]",
            Bracket::Brace => "}",
            Bracket::Substitution => "}`",
        });
    }
    if statement_ends {
        text.push(';');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The target at the end of `source`.
    fn target(source: &str) -> MemberTarget {
        member_target(source, source.len())
    }

    fn path(path: &str) -> MemberTarget {
        MemberTarget::Path(path.to_string())
    }

    #[test]
    fn globals_and_their_members_are_paths() {
        assert_eq!(target("bro."), path("bro"));
        assert_eq!(target("bro.set"), path("bro"));
        assert_eq!(target("client.global."), path("client.global"));
        assert_eq!(target("if (req?."), path("req"));
    }

    #[test]
    fn variables_are_followed_to_their_initializer() {
        assert_eq!(
            target("const g = client.global;\nconst same = g;\nsame."),
            path("client.global")
        );
        assert_eq!(
            target("function f() {\n  const h = request.headers;\n  return h.fi"),
            path("request.headers")
        );
    }

    #[test]
    fn the_cursor_may_sit_inside_the_member() {
        let source = "bro.getEnvVar('a');";
        let offset = source.find("Env").expect("in source");
        assert_eq!(member_target(source, offset), path("bro"));
    }

    #[test]
    fn the_next_line_does_not_join_the_access() {
        let source = "bro.\nbro.setVar('a', 1);";
        assert_eq!(member_target(source, 4), path("bro"));
    }

    #[test]
    fn values_that_may_change_or_are_not_paths_are_unknown() {
        assert_eq!(
            target("let g = client.global;\ng = {};\ng."),
            MemberTarget::Unknown
        );
        assert_eq!(
            target("const { global } = client;\nglobal."),
            MemberTarget::Unknown
        );
        assert_eq!(target("bro.getEnvVar('a')."), MemberTarget::Unknown);
        assert_eq!(target("req.headers['x']."), MemberTarget::Unknown);
        assert_eq!(target("const a = a;\na."), MemberTarget::Unknown);
    }

    #[test]
    fn a_shadowing_declaration_is_followed() {
        assert_eq!(target("const bro = req;\nbro."), path("req"));
        assert_eq!(target("const bro = {};\nbro."), MemberTarget::Unknown);
    }

    #[test]
    fn text_outside_code_is_unknown() {
        assert_eq!(target("// bro."), MemberTarget::Unknown);
        assert_eq!(target("const text = 'bro."), MemberTarget::Unknown);
        assert_eq!(target("/* bro."), MemberTarget::Unknown);
        assert_eq!(target("const text = `bro."), MemberTarget::Unknown);
        assert_eq!(target("const total = "), MemberTarget::Unknown);
    }

    #[test]
    fn unclosed_brackets_before_the_cursor_are_closed() {
        assert_eq!(
            target("if (res.status === 200) {\n  bro.setEnvVar('a', res."),
            path("res")
        );
        assert_eq!(target("console.log(`${req.url} and ${req."), path("req"));
        assert_eq!(target("const s = ')'; // (\n[bro."), path("bro"));
    }

    #[test]
    fn a_broken_script_is_not_taken_for_one_without_the_access() {
        assert_ne!(target("const = ;\nbro."), MemberTarget::Unknown);
    }
}
