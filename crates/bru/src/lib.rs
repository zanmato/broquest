//! Parser for the `.bru` files of [Bruno](https://www.usebruno.com):
//! requests, collection and folder settings, and environments.
//!
//! A file is a list of [`Block`]s such as `headers { ... }`. The parser knows
//! which blocks hold pairs and which hold text, and leaves what they mean to
//! the caller. It follows the grammar of Bruno's own parser, and is tested
//! against that parser's specs. A malformed file is an error, but a block
//! with a name this crate does not know is kept as [`Content::Unknown`].

mod parser;

pub use parser::parse;

/// A parsed `.bru` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BruFile {
    pub blocks: Vec<Block>,
}

/// One `name { ... }` or `name [ ... ]` of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub name: String,
    /// The 1 based line the block starts on.
    pub line: usize,
    pub content: Content,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// `name: value` lines, or the names of `vars:secret [ ... ]`, whose
    /// values are empty.
    Pairs(Vec<Pair>),
    /// A body, a script or docs, with its indentation removed.
    Text(String),
    /// The source of a block this crate does not know.
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub name: String,
    pub value: Value,
    /// False for a pair written as `~name: value`.
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    /// `[`, one word per line, and `]`, as for a request's tags.
    List(Vec<String>),
}

impl Value {
    /// The text, or nothing for a list.
    pub fn as_str(&self) -> &str {
        match self {
            Value::Text(text) => text,
            Value::List(_) => "",
        }
    }
}

/// Files picked for a form field, written as
/// `@file(a.png|b.png) @contentType(image/png)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub paths: Vec<String>,
    pub content_type: Option<String>,
}

impl Pair {
    /// The files this form field sends, when it is a file field.
    pub fn file(&self) -> Option<FileRef> {
        let (value, content_type) = self.text_and_content_type();
        let paths = value.strip_prefix("@file(")?.strip_suffix(')')?;
        Some(FileRef {
            paths: paths.split('|').map(str::to_string).collect(),
            content_type: content_type.map(str::to_string),
        })
    }

    /// The value of a multipart field without its `@contentType(...)`, and
    /// that type.
    pub fn text_and_content_type(&self) -> (&str, Option<&str>) {
        let value = self.value.as_str();
        value
            .strip_suffix(')')
            .and_then(|rest| rest.split_once("@contentType("))
            .map_or((value, None), |(text, content_type)| {
                (text.trim_end(), Some(content_type))
            })
    }
}

impl BruFile {
    /// The pairs of every block called `name`, disabled ones included.
    pub fn pairs(&self, name: &str) -> impl Iterator<Item = &Pair> {
        self.named(name)
            .filter_map(|block| match &block.content {
                Content::Pairs(pairs) => Some(pairs),
                _ => None,
            })
            .flatten()
    }

    /// The value of the enabled `key` in the block called `block`.
    pub fn get(&self, block: &str, key: &str) -> Option<&str> {
        self.pairs(block)
            .filter(|pair| pair.enabled && pair.name == key)
            .last()
            .map(|pair| pair.value.as_str())
    }

    /// The text of the block called `name`.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.named(name)
            .filter_map(|block| match &block.content {
                Content::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .last()
    }

    pub fn has(&self, name: &str) -> bool {
        self.blocks.iter().any(|block| block.name == name)
    }

    fn named(&self, name: &str) -> impl Iterator<Item = &Block> {
        self.blocks.iter().filter(move |block| block.name == name)
    }
}

/// Why a file could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// 1 based.
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for Error {}
