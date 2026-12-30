use crate::{Block, BruFile, Content, Error, Pair, Value};

/// How the inside of a block is written.
enum Kind {
    Pairs,
    /// Pairs whose names are expressions, so they can hold spaces.
    Assertions,
    Text,
    Names,
}

/// The kind of the block called `name`, or None for one not known here.
fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "meta"
        | "get"
        | "post"
        | "put"
        | "delete"
        | "patch"
        | "options"
        | "head"
        | "connect"
        | "trace"
        | "http"
        | "grpc"
        | "ws"
        | "headers"
        | "metadata"
        | "query"
        | "params:path"
        | "params:query"
        | "vars"
        | "vars:pre-request"
        | "vars:post-response"
        | "settings"
        | "body:form-urlencoded"
        | "body:multipart-form"
        | "body:file"
        | "body:grpc"
        | "body:ws"
        | "auth" => Kind::Pairs,
        "body"
        | "body:json"
        | "body:text"
        | "body:xml"
        | "body:sparql"
        | "body:graphql"
        | "body:graphql:vars"
        | "script:pre-request"
        | "script:post-response"
        | "tests"
        | "docs"
        | "example" => Kind::Text,
        "assert" => Kind::Assertions,
        "vars:secret" => Kind::Names,
        _ if name.starts_with("auth:") => Kind::Pairs,
        _ => return None,
    })
}

/// Parse a request, a `collection.bru`, a `folder.bru` or an environment.
pub fn parse(source: &str) -> Result<BruFile, Error> {
    let source = source.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut parser = Parser {
        source: &source,
        pos: 0,
    };
    let mut file = BruFile::default();
    while let Some(block) = parser.block()? {
        file.blocks.push(block);
    }
    Ok(file)
}

struct Parser<'a> {
    source: &'a str,
    pos: usize,
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\t'
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.source[self.pos..]
    }

    /// The text up to the end of the line.
    fn line(&self) -> &'a str {
        self.rest().split('\n').next().unwrap_or_default()
    }

    /// Go to the start of the next line, or to the end of the source.
    fn next_line(&mut self) {
        self.pos = (self.pos + self.line().len() + 1).min(self.source.len());
    }

    fn skip(&mut self, matches: impl Fn(char) -> bool) {
        let rest = self.rest();
        self.pos += rest.len() - rest.trim_start_matches(matches).len();
    }

    fn error_at<T>(&self, pos: usize, message: impl Into<String>) -> Result<T, Error> {
        Err(Error {
            line: self.source[..pos].matches('\n').count() + 1,
            message: message.into(),
        })
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T, Error> {
        self.error_at(self.pos, message)
    }

    fn block(&mut self) -> Result<Option<Block>, Error> {
        self.skip(char::is_whitespace);
        if self.rest().is_empty() {
            return Ok(None);
        }

        let start = self.pos;
        self.skip(|c| c.is_alphanumeric() || matches!(c, ':' | '-' | '_'));
        let name = self.source[start..self.pos].to_string();
        self.skip(is_space);
        let open = self.rest().chars().next();
        if name.is_empty() || !matches!(open, Some('{' | '[')) {
            let line = self.source[start..].lines().next().unwrap_or_default();
            return self.error_at(start, format!("expected a block, found \"{line}\""));
        }
        self.pos += 1;

        let content = match (kind(&name), open) {
            (Some(Kind::Pairs), Some('{')) => Content::Pairs(self.pairs(start, false)?),
            (Some(Kind::Assertions), Some('{')) => Content::Pairs(self.pairs(start, true)?),
            (Some(Kind::Text), Some('{')) => Content::Text(outdent(self.until(start, "\n}")?)),
            (Some(Kind::Names), Some('[')) => Content::Pairs(self.names(start)?),
            (Some(_), _) => {
                return self.error_at(start, format!("wrong bracket after \"{name}\""));
            }
            (None, Some('[')) => Content::Unknown(self.until(start, "\n]")?.to_string()),
            (None, _) => Content::Unknown(self.until(start, "\n}")?.to_string()),
        };
        Ok(Some(Block {
            name,
            line: self.source[..start].matches('\n').count() + 1,
            content,
        }))
    }

    /// The text up to `end`, which is passed.
    fn until(&mut self, block_start: usize, end: &str) -> Result<&'a str, Error> {
        let Some(len) = self.rest().find(end) else {
            return self.error_at(block_start, "the block is not closed");
        };
        let text = &self.rest()[..len];
        self.pos += len + end.len();
        Ok(text)
    }

    /// `vars:secret [a, ~b]`, on one line or more.
    fn names(&mut self, block_start: usize) -> Result<Vec<Pair>, Error> {
        let start = self.pos;
        let text = self.until(block_start, "]")?;
        let mut pairs = Vec::new();
        for name in text.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name.contains(char::is_whitespace) || name.contains('[') {
                return self.error_at(start, format!("expected a comma in \"{name}\""));
            }
            let (name, enabled) = enabled(name);
            pairs.push(Pair {
                name: name.to_string(),
                value: Value::Text(String::new()),
                enabled,
            });
        }
        Ok(pairs)
    }

    /// Pairs up to a line that starts with `}`, which is passed.
    fn pairs(&mut self, block_start: usize, assertions: bool) -> Result<Vec<Pair>, Error> {
        let mut pairs = Vec::new();
        loop {
            if self.rest().is_empty() {
                return self.error_at(block_start, "the block is not closed");
            }
            let at_line_start = self.source[..self.pos].ends_with('\n');
            if at_line_start && self.rest().starts_with('}') {
                self.pos += 1;
                return Ok(pairs);
            }
            if self.line().trim().is_empty() {
                self.next_line();
                continue;
            }
            pairs.push(self.pair(assertions)?);
        }
    }

    fn pair(&mut self, assertion: bool) -> Result<Pair, Error> {
        self.skip(is_space);
        let line = self.line();
        let quoted = if assertion { None } else { quoted_name(line) };
        let (name, enabled, len) = match quoted {
            Some(quoted) => quoted,
            None => {
                let end = |c: char| c == ':' || (!assertion && is_space(c));
                let raw = &line[..line.find(end).unwrap_or(line.len())];
                let (name, enabled) = enabled(raw.trim());
                (name.to_string(), enabled, raw.len())
            }
        };
        let after = line[len..].trim_start_matches(is_space);
        if !after.starts_with(':') {
            return self.error(format!("expected \"name: value\", found \"{line}\""));
        }
        self.pos += line.len() - after.len() + 1;
        self.skip(is_space);
        Ok(Pair {
            name,
            value: self.value()?,
            enabled,
        })
    }

    /// A value and the rest of its last line.
    fn value(&mut self) -> Result<Value, Error> {
        let line = self.line();
        if line == "["
            && let Some(list) = self.list()
        {
            return Ok(Value::List(list));
        }
        if let Some(after) = line.strip_prefix("'''") {
            // Quotes on the first line only: nothing to unindent.
            if let Some(text) = after.trim_end().strip_suffix("'''") {
                self.next_line();
                return Ok(Value::Text(text.trim().to_string()));
            }
            if let Some(text) = self.multiline()? {
                return Ok(Value::Text(text));
            }
        }
        self.next_line();
        Ok(Value::Text(line.trim().to_string()))
    }

    /// Text between `'''` and a line that ends with `'''`, indented by four
    /// spaces. None when it is never closed.
    fn multiline(&mut self) -> Result<Option<String>, Error> {
        let start = self.pos;
        let mut lines = vec![&self.line()[3..]];
        self.next_line();
        while !self.rest().is_empty() {
            let line = self.line();
            if let Some(last) = line.trim_end_matches(is_space).strip_suffix("'''") {
                self.next_line();
                lines.push(unindent(last, 4));
                return Ok(Some(lines.join("\n").trim().to_string()));
            }
            lines.push(unindent(line, 4));
            self.next_line();
        }
        self.pos = start;
        Ok(None)
    }

    /// A `[` list, one word on each line. None, without moving, when what
    /// follows is not one.
    fn list(&mut self) -> Option<Vec<String>> {
        let start = self.pos;
        let mut items = Vec::new();
        self.next_line();
        while !self.rest().is_empty() {
            let line = self.line();
            let word = line.trim_matches(is_space);
            if word == "]" && !items.is_empty() {
                self.next_line();
                return Some(items);
            }
            let is_word = !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
            if is_word && line.starts_with(is_space) {
                items.push(word.to_string());
            } else if !line.is_empty() {
                break;
            }
            self.next_line();
        }
        self.pos = start;
        None
    }
}

/// A name without the `~` that disables it.
fn enabled(name: &str) -> (&str, bool) {
    name.strip_prefix('~')
        .map_or((name, true), |name| (name, false))
}

/// The name at the start of `line` when it is written as `"name"` or
/// `~"name"`, whether it is enabled, and its length in the source.
fn quoted_name(line: &str) -> Option<(String, bool, usize)> {
    let (rest, enabled) = enabled(line);
    let quoted = rest.strip_prefix('"')?;
    let mut name = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((name, enabled, line.len() - quoted.len() + at + 1)),
            '\\' if chars.next_if(|(_, next)| *next == '"').is_some() => name.push('"'),
            _ => name.push(c),
        }
    }
    None
}

/// `line` without up to `width` leading spaces.
fn unindent(line: &str, width: usize) -> &str {
    let indent = line
        .chars()
        .take(width)
        .take_while(|c| is_space(*c))
        .count();
    &line[indent..]
}

/// The text of a block, whose lines are indented by two spaces.
fn outdent(text: &str) -> String {
    text.trim_start_matches('\n')
        .split('\n')
        .map(|line| line.strip_prefix("  ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(source: &str) -> String {
        parse(source).unwrap_err().to_string()
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(
            error("meta {\n  name: a\n}\n\nheaders {\n  a: 1\n  foo\n}\n"),
            "line 7: expected \"name: value\", found \"foo\""
        );
        assert_eq!(
            error("\nbody:json {\n  {}\n"),
            "line 2: the block is not closed"
        );
        assert_eq!(
            error("meta {\n}\nwhat now\n"),
            "line 3: expected a block, found \"what now\""
        );
    }

    #[test]
    fn unknown_blocks_are_kept() {
        let file = parse("app:new {\n  anything ] goes\n}\n\nmeta {\n  name: a\n}\n").unwrap();
        assert_eq!(
            file.blocks[0].content,
            Content::Unknown("\n  anything ] goes".to_string())
        );
        assert_eq!(file.get("meta", "name"), Some("a"));
    }

    #[test]
    fn windows_line_endings() {
        let file =
            parse("body:text {\r\n  a\r\n  b\r\n}\r\n\r\nget {\r\n  url: x\r\n}\r\n").unwrap();
        assert_eq!(file.text("body:text"), Some("a\nb"));
        assert_eq!(file.get("get", "url"), Some("x"));
    }

    #[test]
    fn empty_and_unindented_text() {
        let file = parse("docs {\n}\n\ntests {\na\n    b\n}\n").unwrap();
        assert_eq!(file.text("docs"), Some(""));
        assert_eq!(file.text("tests"), Some("a\n  b"));
    }

    #[test]
    fn disabled_pairs_are_not_values() {
        let file = parse("auth:bearer {\n  ~token: a\n}\n").unwrap();
        assert_eq!(file.get("auth:bearer", "token"), None);
        assert_eq!(file.pairs("auth:bearer").count(), 1);
    }

    #[test]
    fn form_files() {
        let file = parse(
            "body:multipart-form {\n  a: @file(x.png|y.png) @contentType(image/png)\n  b: text @contentType(text/csv)\n  c: plain\n}\n",
        )
        .unwrap();
        let pairs: Vec<_> = file.pairs("body:multipart-form").collect();
        let files = pairs[0].file().unwrap();
        assert_eq!(files.paths, ["x.png", "y.png"]);
        assert_eq!(files.content_type.as_deref(), Some("image/png"));
        assert_eq!(pairs[1].file(), None);
        assert_eq!(pairs[1].text_and_content_type(), ("text", Some("text/csv")));
        assert_eq!(pairs[2].text_and_content_type(), ("plain", None));
    }
}
