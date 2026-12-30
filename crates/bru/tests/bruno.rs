//! Compares this parser with Bruno's own, on the inputs of its specs. The
//! cases in `bruno/cases.json` are recorded with `bruno/record.js`.
//!
//! `BRU_CASES=file.json cargo test -p bru` checks another recording, such as
//! one of your own collections.

use bru::{BruFile, Content, Pair, Value, parse};
use serde_json::{Map, Value as Json, json};

fn value(pair: &Pair) -> Json {
    match &pair.value {
        Value::Text(text) => json!(text),
        Value::List(items) => json!(items),
    }
}

/// `name: value` pairs as an object.
fn object(pairs: &[Pair]) -> Map<String, Json> {
    pairs
        .iter()
        .map(|pair| {
            let disabled = if pair.enabled { "" } else { "~" };
            (format!("{disabled}{}", pair.name), value(pair))
        })
        .collect()
}

fn list(pairs: &[Pair], extra: impl Fn(&Pair, &mut Json)) -> Json {
    pairs
        .iter()
        .map(|pair| {
            let mut entry =
                json!({ "name": pair.name, "value": value(pair), "enabled": pair.enabled });
            extra(pair, &mut entry);
            entry
        })
        .collect()
}

fn vars(pairs: &[Pair]) -> Json {
    list(pairs, |pair, entry| {
        entry["local"] = json!(pair.name.starts_with('@'));
        entry["name"] = json!(pair.name.trim_start_matches('@'));
    })
}

fn camel_case(name: &str) -> String {
    let mut words = name.split('_');
    let first = words.next().unwrap_or_default().to_string();
    words.fold(first, |result, word| {
        result + &word[..1].to_uppercase() + &word[1..]
    })
}

/// Merge `new` into `target` the way Bruno merges its blocks.
fn merge(target: &mut Json, new: Json) {
    match (target, new) {
        (Json::Object(target), Json::Object(new)) => {
            for (key, value) in new {
                merge(target.entry(key).or_insert(Json::Null), value);
            }
        }
        (Json::Array(target), Json::Array(new)) => target.extend(new),
        (target, new) => *target = new,
    }
}

/// The file as Bruno's parsers give it.
fn to_json(file: &BruFile, kind: &str) -> Json {
    let mut result = json!({});
    if kind == "environment" {
        result = json!({ "variables": [] });
    }
    for block in &file.blocks {
        let name = block.name.as_str();
        let json = match &block.content {
            Content::Unknown(_) => panic!("unknown block {name}"),
            Content::Text(text) => match name {
                "body" => json!({ "http": { "body": "json" }, "body": { "json": text } }),
                "body:graphql" => json!({ "body": { "graphql": { "query": text } } }),
                "body:graphql:vars" => json!({ "body": { "graphql": { "variables": text } } }),
                "script:pre-request" => json!({ "script": { "req": text } }),
                "script:post-response" => json!({ "script": { "res": text } }),
                "example" => json!({ "examples": [null] }),
                "tests" | "docs" => json!({ name: text }),
                _ => json!({ "body": { name.strip_prefix("body:").unwrap(): text } }),
            },
            Content::Pairs(pairs) => match name {
                "meta" if kind == "collection" => {
                    let mut meta = object(pairs);
                    meta.insert("type".into(), json!("collection"));
                    json!({ "meta": meta })
                }
                "meta" => {
                    let mut meta = object(pairs);
                    meta.entry("seq").or_insert(json!(1));
                    meta.entry("type").or_insert(json!("http"));
                    json!({ "meta": meta })
                }
                "http" => json!({ "http": object(pairs) }),
                "get" | "post" | "put" | "delete" | "patch" | "options" | "head" | "connect"
                | "trace" => {
                    let mut http = object(pairs);
                    http.insert("method".into(), json!(name));
                    json!({ "http": http })
                }
                "query" if kind == "collection" => json!({ "query": list(pairs, |_, _| {}) }),
                "query" | "params:query" | "params:path" => {
                    let kind = if name == "params:path" {
                        "path"
                    } else {
                        "query"
                    };
                    json!({ "params": list(pairs, |_, entry| entry["type"] = json!(kind)) })
                }
                "headers" | "metadata" => json!({ name: list(pairs, |_, _| {}) }),
                "assert" => json!({ "assertions": list(pairs, |_, _| {}) }),
                "vars" | "vars:secret" => {
                    let secret = name == "vars:secret";
                    json!({ "variables": list(pairs, |_, entry| entry["secret"] = json!(secret)) })
                }
                "vars:pre-request" => json!({ "vars": { "req": vars(pairs) } }),
                "vars:post-response" => json!({ "vars": { "res": vars(pairs) } }),
                "settings" => json!({ "settings": object(pairs) }),
                "auth" => json!({ "auth": object(pairs) }),
                "body:form-urlencoded" => {
                    json!({ "body": { "formUrlEncoded": list(pairs, |_, _| {}) } })
                }
                "body:multipart-form" => {
                    let fields = list(pairs, |pair, entry| {
                        let (text, content_type) = pair.text_and_content_type();
                        entry["type"] = json!("text");
                        entry["value"] = json!(text);
                        entry["contentType"] = json!(content_type.unwrap_or_default());
                        if let Some(file) = pair.file() {
                            entry["type"] = json!("file");
                            entry["value"] = json!(file.paths);
                        }
                    });
                    json!({ "body": { "multipartForm": fields } })
                }
                "body:file" => {
                    let files: Json = pairs
                        .iter()
                        .map(|pair| {
                            let file = pair.file().unwrap();
                            json!({
                                "filePath": file.paths[0],
                                "contentType": file.content_type.unwrap_or_default(),
                                "selected": pair.enabled,
                            })
                        })
                        .collect();
                    json!({ "body": { "file": files } })
                }
                "body:ws" | "body:grpc" => {
                    let mode = name.strip_prefix("body:").unwrap();
                    json!({ "body": { "mode": mode, mode: [object(pairs)] } })
                }
                "auth:oauth2" => {
                    let auth: Map<_, _> = pairs
                        .iter()
                        .map(|pair| (camel_case(&pair.name), value(pair)))
                        .collect();
                    json!({ "auth": { "oauth2": auth } })
                }
                _ if name.starts_with("auth:oauth2:additional_params:") => {
                    let key = name
                        .trim_start_matches("auth:oauth2:additional_params:")
                        .replace(':', "_")
                        .replace("_req_body", "_req_bodyvalues");
                    let key = format!("oauth2_additional_parameters_{key}");
                    json!({ key: list(pairs, |_, _| {}) })
                }
                _ if name.starts_with("auth:") => {
                    json!({ "auth": { name.strip_prefix("auth:").unwrap(): object(pairs) } })
                }
                _ => panic!("no mapping for {name}"),
            },
        };
        merge(&mut result, json);
    }
    if let Some(examples) = result.get_mut("examples") {
        *examples = json!(examples.as_array().unwrap().len());
    }
    result
}

/// Bruno fills in defaults for these blocks, and reads numbers and switches
/// from their text. Keep what the file says, as text.
fn without_defaults(expected: &mut Json, actual: &Json) {
    fn text(value: &Json) -> Json {
        match value {
            Json::Bool(_) | Json::Number(_) => json!(value.to_string()),
            other => other.clone(),
        }
    }
    let mut paths = vec!["/settings".to_string()];
    if let Some(auth) = expected.get("auth").and_then(Json::as_object) {
        paths.extend(auth.keys().map(|key| format!("/auth/{key}")));
    }
    for path in paths {
        let written = actual.pointer(&path).and_then(Json::as_object);
        if let (Some(Json::Object(block)), Some(written)) = (expected.pointer_mut(&path), written) {
            block.retain(|key, _| written.get(key).is_some_and(|value| value != ""));
            for value in block.values_mut() {
                *value = text(value);
            }
        }
    }
}

/// Values left empty in the file, which Bruno may have replaced.
fn without_empty(actual: &mut Json) {
    let mut blocks: Vec<&mut Json> = Vec::new();
    if let Json::Object(file) = actual {
        for (name, block) in file.iter_mut() {
            match name.as_str() {
                "settings" => blocks.push(block),
                "auth" => blocks.extend(block.as_object_mut().unwrap().values_mut()),
                _ => {}
            }
        }
    }
    for block in blocks {
        if let Json::Object(block) = block {
            block.retain(|_, value| value != "");
        }
    }
}

fn check(cases: &str) -> usize {
    let cases: Vec<Json> = serde_json::from_str(cases).unwrap();
    let mut failures = Vec::new();
    for case in &cases {
        let kind = case["kind"].as_str().unwrap();
        let parsed = parse(case["input"].as_str().unwrap());
        match (case.get("output"), parsed) {
            (None, Err(_)) => {}
            (None, Ok(_)) => failures.push(format!("{}: should be an error", case["name"])),
            (Some(_), Err(error)) => failures.push(format!("{}: {error}", case["name"])),
            (Some(expected), Ok(file)) => {
                let mut expected = expected.clone();
                let mut actual = to_json(&file, kind);
                without_defaults(&mut expected, &actual);
                without_empty(&mut actual);
                if actual != expected {
                    failures.push(format!(
                        "{}\n  bruno: {expected}\n  here:  {actual}",
                        case["name"]
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures[..failures.len().min(10)].join("\n")
    );
    cases.len()
}

#[test]
fn bruno_specs() {
    assert!(check(include_str!("bruno/cases.json")) > 80);
}

#[test]
fn own_recording() {
    if let Ok(path) = std::env::var("BRU_CASES") {
        let count = check(&std::fs::read_to_string(path).unwrap());
        println!("{count} cases match");
    }
}
