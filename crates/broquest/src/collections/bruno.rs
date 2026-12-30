//! Imports a Bruno collection, a folder with a `bruno.json` and `.bru` files,
//! as a collection in Broquest's own format.
//!
//! Broquest has no place for some of what Bruno stores, so the import moves
//! it: nested folders become one group each, and what a collection or folder
//! adds to its requests (headers, scripts, folder variables and folder auth)
//! is copied into them. What is lost is reported as a warning.

use anyhow::{Context as _, Result};
use bru::{BruFile, Content};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::types::{
    CollectionMeta, CollectionToml, EnvironmentToml, EnvironmentVariable, RequestToml,
};
use crate::domain::{
    AuthType, BasicAuth, ContentType, DigestAuth, HttpMethod, KeyAuth, KeyValuePair, OAuth2Auth,
    OAuth2ClientAuth, OAuth2GrantType, RequestData, is_json_mime,
};
use crate::scripting::{ScriptContext, script_globals};

/// What an import made of a Bruno collection.
#[derive(Debug)]
pub struct BrunoImport {
    pub requests: usize,
    /// What could not be taken over, each with the file it is about.
    pub warnings: Vec<String>,
}

/// Whether `dir` is a Bruno collection of `.bru` files.
pub fn is_bruno_collection(dir: &Path) -> bool {
    dir.join("bruno.json").is_file()
}

/// The name of the Bruno collection in `source`, or why it can't be imported.
pub(super) fn bruno_collection_name(source: &Path) -> Result<String> {
    Ok(collection_name(source, &read_config(source)?))
}

/// Convert the Bruno collection in `source` into `dir`, which has to be new or
/// empty. What `form` has, the collection as filled in by the user, comes
/// before what Bruno has.
pub(super) fn import_bruno_collection(
    source: &Path,
    dir: &Path,
    form: CollectionToml,
) -> Result<BrunoImport> {
    let mut converted = convert(source)?;
    fill_in(&mut converted.toml, form);
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        anyhow::bail!("{} can't hold a collection", dir.display());
    };
    if dir.exists() && !is_empty_dir(dir) {
        anyhow::bail!("{} is not an empty folder", dir.display());
    }
    // Written under another name first, so that a failure leaves no half
    // collection behind.
    let partial = parent.join(format!(".{}.importing", name.to_string_lossy()));
    fs::create_dir_all(parent)
        .and_then(|()| fs::create_dir(&partial))
        .with_context(|| format!("Failed to create {}", partial.display()))?;
    let written = write(&converted, &partial).and_then(|()| {
        // Fails when the folder has got files since it was looked at.
        if dir.exists() {
            fs::remove_dir(dir)?;
        }
        fs::rename(&partial, dir).with_context(|| format!("Failed to create {}", dir.display()))
    });
    if let Err(error) = written {
        fs::remove_dir_all(&partial).ok();
        return Err(error);
    }
    Ok(BrunoImport {
        requests: converted.requests.len(),
        warnings: converted.warnings,
    })
}

pub(super) fn is_empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

/// Put what the user filled in for the new collection over the converted one.
fn fill_in(toml: &mut CollectionToml, form: CollectionToml) {
    let collection = &mut toml.collection;
    if !form.collection.name.trim().is_empty() {
        collection.name = form.collection.name;
    }
    collection.docs = form.collection.docs.or(collection.docs.take());
    collection.auth = form.collection.auth.or(collection.auth.take());
    collection.vars = merge(&collection.vars, form.collection.vars, false);
    toml.environments
        .retain(|env| !form.environments.iter().any(|own| own.name == env.name));
    toml.environments.extend(form.environments);
}

fn read_config(source: &Path) -> Result<serde_json::Value> {
    if !is_bruno_collection(source) {
        if super::find_opencollection_file(source).is_some() {
            anyhow::bail!("this collection needs no import, use Open Collection for it");
        }
        anyhow::bail!("{} has no bruno.json", source.display());
    }
    let config = fs::read_to_string(source.join("bruno.json"))?;
    serde_json::from_str(&config).context("bruno.json is not valid")
}

fn collection_name(source: &Path, config: &serde_json::Value) -> String {
    match config["name"].as_str().unwrap_or_default().trim() {
        "" => source
            .file_name()
            .map_or("Bruno".into(), |name| name.to_string_lossy().to_string()),
        name => name.to_string(),
    }
}

struct Converted {
    toml: CollectionToml,
    requests: Vec<ConvertedRequest>,
    warnings: Vec<String>,
}

struct ConvertedRequest {
    group: Option<String>,
    seq: String,
    data: RequestData,
}

fn write(converted: &Converted, dir: &Path) -> Result<()> {
    let write = |path: PathBuf, content: String| {
        fs::write(&path, content).with_context(|| format!("Failed to write {}", path.display()))
    };
    write(
        dir.join("collection.toml"),
        toml::to_string_pretty(&converted.toml)?,
    )?;
    for request in &converted.requests {
        let folder = match &request.group {
            Some(group) => dir.join(group),
            None => dir.to_path_buf(),
        };
        fs::create_dir_all(&folder)?;
        let mut toml: RequestToml = request.data.clone().into();
        toml.meta.seq = request.seq.clone();
        write(
            folder.join(format!("{}.toml", request.data.name)),
            toml::to_string_pretty(&toml)?,
        )?;
    }
    Ok(())
}

/// What requests take over from the collection and the folders they are in.
#[derive(Clone, Default)]
struct Inherited {
    headers: Vec<KeyValuePair>,
    vars: Vec<KeyValuePair>,
    /// The auth of the closest folder that sets one. The collection's stays
    /// on the collection, where requests inherit it from.
    auth: Option<AuthType>,
    pre_request: Vec<String>,
    post_response: Vec<String>,
}

impl Inherited {
    /// Add the headers and scripts of a `collection.bru` or `folder.bru`.
    fn add(&mut self, settings: &BruFile) {
        self.headers = merge(&self.headers, pairs(settings, "headers"), true);
        self.pre_request
            .extend(script(settings, "script:pre-request"));
        self.post_response
            .extend(script(settings, "script:post-response"));
        self.post_response.extend(script(settings, "tests"));
    }
}

/// The warnings about one file.
struct Warnings<'a> {
    file: String,
    all: &'a mut Vec<String>,
}

impl Warnings<'_> {
    fn add(&mut self, message: impl std::fmt::Display) {
        self.all.push(format!("{}: {message}", self.file));
    }
}

fn read(path: &Path) -> Result<BruFile> {
    Ok(bru::parse(&fs::read_to_string(path)?)?)
}

/// The parsed file, or None when it does not exist. One that can't be read
/// is reported.
fn read_optional(path: &Path, warn: &mut Warnings) -> Option<BruFile> {
    path.exists().then(|| read(path)).and_then(|file| {
        file.inspect_err(|e| warn.add(format_args!("left out, {e}")))
            .ok()
    })
}

fn convert(source: &Path) -> Result<Converted> {
    let config = read_config(source)?;
    let name = collection_name(source, &config);
    let mut warnings = Vec::new();

    if config["proxy"]["enabled"] == true || config["proxy"]["enabled"] == "true" {
        warnings.push("bruno.json: the proxy is not taken over".to_string());
    }
    if config["clientCertificates"]["certs"]
        .as_array()
        .is_some_and(|certs| !certs.is_empty())
    {
        warnings.push("bruno.json: client certificates are not taken over".to_string());
    }

    let mut inherited = Inherited::default();
    let mut warn = Warnings {
        file: "collection.bru".to_string(),
        all: &mut warnings,
    };
    let settings = read_optional(&source.join("collection.bru"), &mut warn).unwrap_or_default();
    report_unsupported(&settings, &mut warn);
    inherited.add(&settings);
    let toml = CollectionToml {
        collection: CollectionMeta {
            name,
            version: config["version"].as_str().unwrap_or("1").to_string(),
            collection_type: "collection".to_string(),
            docs: settings
                .text("docs")
                .filter(|docs| !docs.trim().is_empty())
                .map(str::to_string),
            ignore: config["ignore"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.as_str().map(str::to_string))
                .collect(),
            auth: settings
                .get("auth", "mode")
                .map(|mode| auth(mode, &settings, &mut warn))
                .filter(|auth| *auth != AuthType::None),
            vars: vars(&settings),
        },
        environments: environments(&source.join("environments"), &mut warnings)?,
    };

    let mut converter = Converter {
        root: source,
        requests: Vec::new(),
        warnings,
        groups: HashSet::new(),
    };
    converter.folder(source, &[], &inherited)?;
    Ok(Converted {
        toml,
        requests: converter.requests,
        warnings: converter.warnings,
    })
}

struct Converter<'a> {
    root: &'a Path,
    requests: Vec<ConvertedRequest>,
    warnings: Vec<String>,
    /// The lowercase names of the groups so far.
    groups: HashSet<String>,
}

impl Converter<'_> {
    /// Convert the requests in `dir`, `path` below the root, and in the
    /// folders in it.
    fn folder(&mut self, dir: &Path, path: &[String], inherited: &Inherited) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        let (folders, files): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|entry| entry.path().is_dir());

        let mut group = None;
        // A request called "collection" would replace collection.toml.
        let mut names = match path {
            [] => HashSet::from(["collection".to_string()]),
            _ => HashSet::new(),
        };
        for file in files {
            let file_name = file.file_name().to_string_lossy().to_string();
            let Some(stem) = file_name.strip_suffix(".bru") else {
                continue;
            };
            if file_name == "folder.bru" || (path.is_empty() && file_name == "collection.bru") {
                continue;
            }
            let mut warn = Warnings {
                file: [path, std::slice::from_ref(&file_name)].concat().join("/"),
                all: &mut self.warnings,
            };
            let request = match read(&file.path()) {
                Ok(request) => request,
                Err(error) => {
                    warn.add(format_args!("skipped, {error}"));
                    continue;
                }
            };
            let Some(mut data) = convert_request(&request, inherited, self.root, &mut warn) else {
                continue;
            };

            // The name is the file's name too, so it can't hold a slash.
            let name = request.get("meta", "name").unwrap_or_default().trim();
            let usable = !name.is_empty() && !name.contains(['/', '\\']);
            data.name = unique(if usable { name } else { stem }, &mut names);
            // Broquest has one level of groups, so `a/b` becomes `a - b`.
            if group.is_none() && !path.is_empty() {
                group = Some(unique(&path.join(" - "), &mut self.groups));
            }
            self.requests.push(ConvertedRequest {
                group: group.clone(),
                seq: request.get("meta", "seq").unwrap_or("1").to_string(),
                data,
            });
        }

        for folder in folders {
            let name = folder.file_name().to_string_lossy().to_string();
            if name == "node_modules"
                || name.starts_with('.')
                || (path.is_empty() && name == "environments")
            {
                continue;
            }
            let path = [path, &[name]].concat();
            let mut inherited = inherited.clone();
            let mut warn = Warnings {
                file: format!("{}/folder.bru", path.join("/")),
                all: &mut self.warnings,
            };
            if let Some(settings) = read_optional(&folder.path().join("folder.bru"), &mut warn) {
                report_unsupported(&settings, &mut warn);
                inherited.add(&settings);
                inherited.vars = merge(&inherited.vars, vars(&settings), false);
                match settings.get("auth", "mode") {
                    None | Some("inherit") => {}
                    Some(mode) => inherited.auth = Some(auth(mode, &settings, &mut warn)),
                }
            }
            self.folder(&folder.path(), &path, &inherited)?;
        }
        Ok(())
    }
}

/// `base`, or `base 2` and so on when `taken` has it already, ignoring case.
fn unique(base: &str, taken: &mut HashSet<String>) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while !taken.insert(name.to_lowercase()) {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

/// The request without its name, or None when Broquest can't hold it.
fn convert_request(
    file: &BruFile,
    inherited: &Inherited,
    root: &Path,
    warn: &mut Warnings,
) -> Option<RequestData> {
    let request_type = file.get("meta", "type").unwrap_or("http");
    if !matches!(request_type, "http" | "graphql") {
        warn.add(format_args!(
            "skipped, {request_type} requests are not supported"
        ));
        return None;
    }
    let methods = ["get", "post", "put", "delete", "patch", "head", "options"];
    let others = ["connect", "trace", "http"];
    let Some(http) = methods
        .iter()
        .chain(&others)
        .find(|method| file.has(method))
        .copied()
    else {
        warn.add("skipped, it has no request");
        return None;
    };
    let method_name = file.get(http, "method").unwrap_or(http).to_uppercase();
    let Some(method) = HttpMethod::ALL
        .into_iter()
        .find(|method| method.as_str() == method_name)
    else {
        warn.add(format_args!(
            "skipped, the method {method_name} is not supported"
        ));
        return None;
    };

    let mut query_params = pairs(file, "params:query");
    query_params.extend(pairs(file, "query"));
    let mut url = file.get(http, "url").unwrap_or_default().to_string();
    // Bruno repeats the enabled query in the URL. Broquest keeps them apart.
    if !query_params.is_empty()
        && let Some(query) = url.find('?')
    {
        let end = url[query..].find('#').map_or(url.len(), |at| query + at);
        url.replace_range(query..end, "");
    }

    let auth = match auth(file.get(http, "auth").unwrap_or("none"), file, warn) {
        AuthType::Inherit => inherited.auth.clone().unwrap_or(AuthType::Inherit),
        auth => auth,
    };
    let mut headers = merge(&inherited.headers, pairs(file, "headers"), true);
    // `body { ... }` is an old way to write a JSON body, without a mode.
    let default_mode = if file.has("body") { "json" } else { "none" };
    let mode = file.get(http, "body").unwrap_or(default_mode);
    let body = body(mode, file, &mut headers, root, warn);

    let mut pre_request = inherited.pre_request.clone();
    pre_request.extend(script(file, "script:pre-request"));
    let mut post_response = inherited.post_response.clone();
    post_response.extend(script(file, "script:post-response"));
    post_response.extend(script(file, "tests"));
    let pre_request_script = join_scripts(&pre_request);
    let post_response_script = join_scripts(&post_response);
    check_script(&pre_request_script, ScriptContext::PreRequest, warn);
    check_script(&post_response_script, ScriptContext::PostResponse, warn);

    report_unsupported(file, warn);
    if file
        .text("docs")
        .is_some_and(|docs| !docs.trim().is_empty())
    {
        warn.add("the request's docs are left out");
    }

    Some(RequestData {
        method,
        url,
        path_params: pairs(file, "params:path"),
        query_params,
        headers,
        body,
        pre_request_script,
        post_response_script,
        auth,
        vars: merge(&inherited.vars, vars(file), false),
        ..Default::default()
    })
}

/// Report the blocks that nothing is made of.
fn report_unsupported(file: &BruFile, warn: &mut Warnings) {
    if file.pairs("vars:post-response").any(|var| var.enabled) {
        warn.add("post response variables are left out, set them in a script");
    }
    if file.pairs("assert").any(|assertion| assertion.enabled) {
        warn.add("assertions are left out, write them as tests in a script");
    }
    for block in &file.blocks {
        let has_process_env = |text: &str| text.contains("{{process.env.");
        let process_env = match &block.content {
            Content::Unknown(_) => {
                warn.add(format_args!("unknown block \"{}\" is left out", block.name));
                false
            }
            Content::Text(text) => has_process_env(text),
            Content::Pairs(pairs) => pairs.iter().any(|p| has_process_env(p.value.as_str())),
        };
        if process_env {
            warn.add(format_args!(
                "\"{}\" uses {{{{process.env}}}}, use {{{{$processEnv NAME}}}} instead",
                block.name
            ));
        }
    }
}

fn pairs(file: &BruFile, block: &str) -> Vec<KeyValuePair> {
    file.pairs(block)
        .map(|pair| KeyValuePair {
            key: pair.name.clone(),
            value: pair.value.as_str().to_string(),
            enabled: pair.enabled,
        })
        .collect()
}

fn vars(file: &BruFile) -> Vec<KeyValuePair> {
    let mut vars = pairs(file, "vars:pre-request");
    for var in &mut vars {
        // `@name` is a variable local to the request.
        if let Some(name) = var.key.strip_prefix('@') {
            var.key = name.to_string();
        }
    }
    vars
}

/// `own` after `inherited`, without the inherited pairs it replaces.
fn merge(
    inherited: &[KeyValuePair],
    own: Vec<KeyValuePair>,
    ignore_case: bool,
) -> Vec<KeyValuePair> {
    let same = |a: &str, b: &str| a == b || (ignore_case && a.eq_ignore_ascii_case(b));
    let mut merged: Vec<_> = inherited
        .iter()
        .filter(|pair| !own.iter().any(|o| o.enabled && same(&o.key, &pair.key)))
        .cloned()
        .collect();
    merged.extend(own);
    merged
}

fn auth(mode: &str, file: &BruFile, warn: &mut Warnings) -> AuthType {
    let block = format!("auth:{mode}");
    let field = |key: &str| file.get(&block, key).unwrap_or_default().to_string();
    let unsupported = || AuthType::Unsupported {
        kind: mode.to_string(),
        raw: file
            .pairs(&block)
            .map(|pair| (pair.name.clone(), pair.value.as_str().into()))
            .collect::<serde_json::Map<_, _>>()
            .into(),
    };
    match mode {
        "none" | "" => AuthType::None,
        "inherit" => AuthType::Inherit,
        "basic" => AuthType::Basic(BasicAuth {
            username: field("username"),
            password: field("password"),
        }),
        "digest" => AuthType::Digest(DigestAuth {
            username: field("username"),
            password: field("password"),
        }),
        "bearer" => AuthType::Key(KeyAuth {
            header: "Authorization".to_string(),
            value: format!("Bearer {}", field("token")),
        }),
        "apikey" if matches!(field("placement").as_str(), "" | "header") => {
            AuthType::Key(KeyAuth {
                header: field("key"),
                value: field("value"),
            })
        }
        "oauth2" => {
            let grant_type = match field("grant_type").as_str() {
                "client_credentials" => OAuth2GrantType::ClientCredentials,
                "authorization_code" => OAuth2GrantType::AuthorizationCode,
                grant => {
                    warn.add(format_args!(
                        "the OAuth2 grant \"{grant}\" is not supported"
                    ));
                    return unsupported();
                }
            };
            if !matches!(field("token_placement").as_str(), "" | "header") {
                warn.add("the OAuth2 token is sent in a header instead of the URL");
            }
            let parameters = "auth:oauth2:additional_params:";
            let token_body = format!("{parameters}access_token_req:body");
            if file
                .blocks
                .iter()
                .any(|b| b.name.starts_with(parameters) && b.name != token_body)
            {
                warn.add("additional OAuth2 parameters are only kept for the token request's body");
            }
            let optional = |key: &str| Some(field(key)).filter(|value| !value.is_empty());
            let defaults = OAuth2Auth::default();
            AuthType::OAuth2(OAuth2Auth {
                grant_type,
                client_id: field("client_id"),
                client_secret: field("client_secret"),
                token_url: field("access_token_url"),
                scope: optional("scope"),
                authorize_url: optional("authorization_url"),
                redirect_url: optional("callback_url"),
                refresh_url: optional("refresh_token_url"),
                client_auth: match field("credentials_placement").as_str() {
                    "basic_auth_header" => OAuth2ClientAuth::BasicHeader,
                    _ => OAuth2ClientAuth::Body,
                },
                extra_params: pairs(file, &token_body),
                state: optional("state"),
                pkce: field("pkce") == "true",
                header_prefix: file
                    .get(&block, "token_header_prefix")
                    .map_or(defaults.header_prefix.clone(), str::to_string),
                auto_fetch: field("auto_fetch_token") != "false",
                token_id: optional("credentials_id")
                    .filter(|id| id != "credentials")
                    .unwrap_or_default(),
                ..defaults
            })
        }
        _ => {
            warn.add(format_args!("the auth \"{mode}\" is not supported"));
            unsupported()
        }
    }
}

/// The request's body. Its type is read from the Content-Type header, so
/// `headers` gets the one Bruno adds when it sends the request.
fn body(
    mode: &str,
    file: &BruFile,
    headers: &mut Vec<KeyValuePair>,
    root: &Path,
    warn: &mut Warnings,
) -> String {
    let block = match mode {
        "none" => return String::new(),
        "json" if file.has("body") => "body",
        "formUrlEncoded" => "body:form-urlencoded",
        "multipartForm" => "body:multipart-form",
        "json" => "body:json",
        "text" => "body:text",
        "xml" => "body:xml",
        "sparql" => "body:sparql",
        "graphql" => "body:graphql",
        _ => {
            warn.add(format_args!("the body \"{mode}\" is not supported"));
            return String::new();
        }
    };
    let mut text = file.text(block).unwrap_or_default().to_string();
    let content_type = match mode {
        "formUrlEncoded" | "multipartForm" => ContentType::Form,
        "xml" => ContentType::Xml,
        "text" | "sparql" => ContentType::Text,
        _ => ContentType::Json,
    };

    if content_type == ContentType::Form {
        text = form(file, block, root, warn);
    } else if mode == "graphql" {
        let variables = match file.text("body:graphql:vars").map(str::trim) {
            None | Some("") => serde_json::json!({}),
            Some(variables) => serde_json::from_str(variables).unwrap_or_else(|_| {
                warn.add("the GraphQL variables are not JSON and are left out");
                serde_json::json!({})
            }),
        };
        let query = serde_json::json!({ "query": text, "variables": variables });
        text = serde_json::to_string_pretty(&query).unwrap_or_default();
    }
    if text.is_empty() {
        return text;
    }

    let header = headers
        .iter_mut()
        .find(|header| header.enabled && header.key.eq_ignore_ascii_case("content-type"));
    match header {
        None => headers.push(KeyValuePair {
            key: "Content-Type".to_string(),
            value: content_type.as_str().to_string(),
            enabled: true,
        }),
        // Another type is fine as long as the body is read back from it: an
        // unknown one counts as JSON, and any text can hold any text.
        Some(header) => {
            let fits = match ContentType::from_header(&header.value) {
                ContentType::Form | ContentType::UrlEncoded => content_type == ContentType::Form,
                ContentType::Html => false,
                _ => content_type != ContentType::Form,
            };
            if !fits {
                // A multipart request has a header of its own, which
                // Broquest makes when the form has a file.
                if mode != "multipartForm" {
                    warn.add(format_args!(
                        "the Content-Type {} is changed to fit the body",
                        header.value
                    ));
                }
                header.value = content_type.as_str().to_string();
            } else if content_type == ContentType::Json && !is_json_mime(&header.value) {
                tracing::debug!("{}: a JSON body sent as {}", warn.file, header.value);
            }
        }
    }
    text
}

/// Form fields as a urlencoded body, where `@path` is a file.
fn form(file: &BruFile, block: &str, root: &Path, warn: &mut Warnings) -> String {
    let mut seen = HashSet::new();
    let mut fields = Vec::new();
    for field in file.pairs(block) {
        if !field.enabled {
            warn.add(format_args!(
                "the disabled form field \"{}\" is left out",
                field.name
            ));
            continue;
        }
        if !seen.insert(&field.name) {
            warn.add(format_args!(
                "the form field \"{}\" is repeated, and only the first is kept",
                field.name
            ));
            continue;
        }
        let name = urlencoding::encode(&field.name);
        if let Some(files) = field.file().filter(|_| block == "body:multipart-form") {
            if files.paths.len() > 1 {
                warn.add(format_args!(
                    "only the first file of the form field \"{}\" is kept",
                    field.name
                ));
            }
            let path = root.join(&files.paths[0]);
            fields.push(format!("{name}=@{}", path.display()));
        } else {
            let (value, _) = match block {
                "body:multipart-form" => field.text_and_content_type(),
                _ => (field.value.as_str(), None),
            };
            fields.push(format!("{name}={}", urlencoding::encode(value)));
        }
    }
    if block == "body:multipart-form" && !fields.iter().any(|field| field.contains("=@")) {
        warn.add("the multipart form has no file, so it is sent urlencoded until one is picked");
    }
    fields.join("&")
}

/// The script in `block`, for Broquest's `bro` and without the `require` of
/// functions that are global here.
fn script(file: &BruFile, block: &str) -> Option<String> {
    let lines: Vec<&str> = file
        .text(block)?
        .lines()
        .filter(|line| !is_needless_require(line))
        .collect();
    let script = replace_word(lines.join("\n").trim(), "bru.", "bro.");
    (!script.is_empty()).then_some(script)
}

/// `const btoa = require('btoa');`, or the same for `atob`.
fn is_needless_require(line: &str) -> bool {
    let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    let line = line.trim_end_matches(';').replace('"', "'");
    ["btoa", "atob"].iter().any(|name| {
        ["var", "let", "const"]
            .iter()
            .any(|keyword| line == format!("{keyword}{name}=require('{name}')"))
    })
}

/// Where `word` starts in `text`, other than inside a longer name.
fn word_starts<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word)
        .map(|(at, _)| at)
        .filter(|at| !text[..*at].ends_with(|c: char| c.is_alphanumeric() || "_$.".contains(c)))
}

fn replace_word(text: &str, word: &str, with: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut end = 0;
    for start in word_starts(text, word) {
        result.push_str(&text[end..start]);
        result.push_str(with);
        end = start + word.len();
    }
    result + &text[end..]
}

/// Scripts that Bruno runs one after the other as one, each in a block of its
/// own so that they can declare the same names.
fn join_scripts(scripts: &[String]) -> Option<String> {
    match scripts {
        [] => None,
        [script] => Some(script.clone()),
        scripts => Some(
            scripts
                .iter()
                .map(|script| format!("{{\n{script}\n}}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
    }
}

/// Report what the script uses that Broquest's runtime does not have.
fn check_script(script: &Option<String>, context: ScriptContext, warn: &mut Warnings) {
    let Some(script) = script else { return };
    for start in word_starts(script, "require(") {
        let call = &script[start..];
        let call = &call[..call.find(')').map_or(call.len(), |end| end + 1)];
        warn.add(format_args!("a script uses {call}, which is not available"));
    }
    let Some(globals) = script_globals(context, Default::default()) else {
        return;
    };
    let mut reported = HashSet::new();
    for object in ["bro", "req", "res"] {
        let members = globals.members_of(object);
        // A response is not there before the request is sent.
        if members.is_empty() {
            continue;
        }
        for start in word_starts(script, &format!("{object}.")) {
            let member: String = script[start + object.len() + 1..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
                .collect();
            if !members.iter().any(|known| known.name == member)
                && reported.insert(format!("{object}.{member}"))
            {
                warn.add(format_args!(
                    "a script uses {object}.{member}, which is not available"
                ));
            }
        }
    }
}

fn environments(dir: &Path, warnings: &mut Vec<String>) -> Result<Vec<EnvironmentToml>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<_>>()?;
    files.sort();

    let mut environments = Vec::new();
    for path in files {
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(name) = file_name.strip_suffix(".bru") else {
            continue;
        };
        let mut warn = Warnings {
            file: format!("environments/{file_name}"),
            all: warnings,
        };
        let Some(file) = read_optional(&path, &mut warn) else {
            continue;
        };
        let mut variables = HashMap::new();
        for (block, secret) in [("vars", false), ("vars:secret", true)] {
            for variable in file.pairs(block) {
                if !variable.enabled {
                    warn.add(format_args!(
                        "the disabled variable \"{}\" is left out",
                        variable.name
                    ));
                    continue;
                }
                variables.insert(
                    variable.name.clone(),
                    EnvironmentVariable {
                        value: variable.value.as_str().to_string(),
                        secret,
                        temporary: false,
                    },
                );
            }
        }
        environments.push(EnvironmentToml {
            name: name.to_string(),
            variables,
        });
    }
    Ok(environments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{CollectionManager, create_empty_collection};

    /// Imports a collection of `files`, and gives its warnings, its
    /// collection.toml and its requests by path, as read back from disk.
    fn import(
        files: &[(&str, &str)],
    ) -> (Vec<String>, CollectionToml, HashMap<String, RequestData>) {
        let dir = std::env::temp_dir().join(format!("broquest-bruno-{}", fastrand::u64(..)));
        let source = dir.join("source");
        let config = ("bruno.json", r#"{"name": "Shop", "version": "1"}"#);
        for (name, content) in files.iter().chain([&config]) {
            let path = source.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let target = dir.join("new/Shop");
        let import = import_bruno_collection(&source, &target, create_empty_collection()).unwrap();

        let toml = CollectionManager::new()
            .read_collection_toml(&target)
            .unwrap();
        let (root, groups) = CollectionManager::load_collection_structure(&target).unwrap();
        let requests: HashMap<_, _> = root
            .into_iter()
            .chain(groups.into_values().flat_map(|group| group.requests))
            .map(|(path, request)| {
                let path = Path::new(&path).strip_prefix(&target).unwrap();
                (path.to_string_lossy().to_string(), request)
            })
            .collect();
        assert_eq!(requests.len(), import.requests);
        fs::remove_dir_all(dir).ok();
        (import.warnings, toml, requests)
    }

    fn pair(key: &str, value: &str, enabled: bool) -> KeyValuePair {
        KeyValuePair {
            key: key.to_string(),
            value: value.to_string(),
            enabled,
        }
    }

    #[test]
    fn requests_keep_their_parts() {
        let (warnings, _, requests) = import(&[(
            "Get order.bru",
            "meta {\n  name: Get order\n  type: http\n  seq: 4\n}\n\nget {\n  url: {{baseUrl}}/orders/:id?page=1#top\n  body: none\n  auth: bearer\n}\n\nparams:query {\n  page: 1\n  ~size: 5\n}\n\nparams:path {\n  id: 7\n}\n\nheaders {\n  X-One: 1\n  ~X-Two: 2\n}\n\nauth:bearer {\n  token: {{token}}\n}\n",
        )]);
        assert!(warnings.is_empty(), "{warnings:?}");
        let request = &requests["Get order.toml"];
        assert_eq!(request.url, "{{baseUrl}}/orders/:id#top");
        assert_eq!(
            request.query_params,
            [pair("page", "1", true), pair("size", "5", false)]
        );
        assert_eq!(request.path_params, [pair("id", "7", true)]);
        assert_eq!(
            request.headers,
            [pair("X-One", "1", true), pair("X-Two", "2", false)]
        );
        assert_eq!(
            request.auth,
            AuthType::Key(KeyAuth {
                header: "Authorization".to_string(),
                value: "Bearer {{token}}".to_string(),
            })
        );
    }

    #[test]
    fn bodies_get_the_content_type_they_are_read_by() {
        let request = |name: &str, mode: &str, block: &str| {
            format!(
                "meta {{\n  name: {name}\n}}\n\npost {{\n  url: x\n  body: {mode}\n}}\n\n{block}"
            )
        };
        let form = request(
            "form",
            "formUrlEncoded",
            "body:form-urlencoded {\n  user: {{user}}\n  empty:\n  ~off: 1\n}\n",
        );
        let xml = request(
            "xml",
            "xml",
            "headers {\n  content-type: application/soap+xml\n}\n\nbody:xml {\n  <a/>\n}\n",
        );
        let graphql = request(
            "graphql",
            "graphql",
            "body:graphql {\n  { a }\n}\n\nbody:graphql:vars {\n  {\"b\": 1}\n}\n",
        );
        let file = request(
            "file",
            "multipartForm",
            "body:multipart-form {\n  doc: @file(a.pdf)\n}\n",
        );
        let (warnings, _, requests) = import(&[
            ("form.bru", &form),
            ("xml.bru", &xml),
            ("graphql.bru", &graphql),
            ("file.bru", &file),
        ]);
        assert_eq!(
            warnings,
            ["form.bru: the disabled form field \"off\" is left out"]
        );

        let form = &requests["form.toml"];
        let mut fields: Vec<_> = form.body.split('&').collect();
        fields.sort();
        assert_eq!(fields, ["empty=", "user=%7B%7Buser%7D%7D"]);
        assert_eq!(form.headers[0].value, "application/x-www-form-urlencoded");
        assert_eq!(requests["xml.toml"].body, "<a/>");
        assert_eq!(requests["xml.toml"].headers.len(), 1);
        let graphql: serde_json::Value =
            serde_json::from_str(&requests["graphql.toml"].body).unwrap();
        assert_eq!(
            graphql,
            serde_json::json!({ "query": "{ a }", "variables": { "b": 1 } })
        );
        let file = urlencoding::decode(&requests["file.toml"].body).unwrap();
        assert!(
            file.starts_with("doc=@/") && file.ends_with("source/a.pdf"),
            "{file}"
        );
    }

    #[test]
    fn nested_folders_become_groups_and_names_match_their_files() {
        let request = |name: &str| format!("meta {{\n  name: {name}\n}}\n\nget {{\n  url: x\n}}\n");
        let (_, _, requests) = import(&[
            ("a/b/get -x.bru", &request("get /x")),
            ("a/one.bru", &request("Same")),
            ("a/two.bru", &request("same")),
            ("collection/x.bru", &request("collection")),
            ("root.bru", &request("collection")),
        ]);
        let mut paths: Vec<_> = requests.keys().map(String::as_str).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "a - b/get -x.toml",
                "a/Same.toml",
                "a/same 2.toml",
                "collection 2.toml",
                "collection/collection.toml",
            ]
        );
        for (path, request) in &requests {
            assert!(path.ends_with(&format!("{}.toml", request.name)), "{path}");
        }
    }

    #[test]
    fn collection_and_folder_settings_reach_their_requests() {
        let request = "meta {\n  name: r\n}\n\nget {\n  url: x\n  auth: inherit\n}\n\nheaders {\n  x-a: own\n}\n\nscript:pre-request {\n  bru.setVar('b', 1);\n}\n";
        let (warnings, toml, requests) = import(&[
            (
                "collection.bru",
                "headers {\n  X-A: collection\n  X-B: collection\n}\n\nauth {\n  mode: basic\n}\n\nauth:basic {\n  username: u\n  password: {{p}}\n}\n\nvars:pre-request {\n  v: 1\n}\n\nscript:pre-request {\n  var btoa = require('btoa');\n  bru.setVar('a', btoa('x'));\n}\n",
            ),
            ("r.bru", request),
            (
                "f/folder.bru",
                "auth {\n  mode: bearer\n}\n\nauth:bearer {\n  token: t\n}\n\nvars:pre-request {\n  folder: 1\n}\n",
            ),
            ("f/r.bru", request),
            (
                "environments/prod.bru",
                "vars {\n  baseUrl: http://x\n  ~old: 1\n}\nvars:secret [\n  key\n]\n",
            ),
        ]);
        assert_eq!(
            warnings,
            ["environments/prod.bru: the disabled variable \"old\" is left out"]
        );
        assert!(matches!(&toml.collection.auth, Some(AuthType::Basic(b)) if b.password == "{{p}}"));
        assert_eq!(toml.collection.vars, [pair("v", "1", true)]);
        let variables = &toml.environments[0].variables;
        assert_eq!(variables["baseUrl"].value, "http://x");
        assert!(variables["key"].secret);

        let root = &requests["r.toml"];
        assert_eq!(root.auth, AuthType::Inherit);
        assert_eq!(
            root.headers,
            [pair("X-B", "collection", true), pair("x-a", "own", true)]
        );
        assert_eq!(
            root.pre_request_script.as_deref(),
            Some("{\nbro.setVar('a', btoa('x'));\n}\n\n{\nbro.setVar('b', 1);\n}")
        );
        let grouped = &requests["f/r.toml"];
        assert!(matches!(&grouped.auth, AuthType::Key(k) if k.value == "Bearer t"));
        assert_eq!(grouped.vars, [pair("folder", "1", true)]);
    }

    #[test]
    fn what_is_lost_is_reported() {
        let (warnings, _, requests) = import(&[
            ("bad.bru", "meta {\n  name\n}\n"),
            ("chat.bru", "meta {\n  name: chat\n  type: ws\n}\n"),
            (
                "s.bru",
                "meta {\n  name: s\n}\n\nhead {\n  url: {{process.env.HOST}}\n  auth: ntlm\n}\n\nauth:ntlm {\n  username: u\n}\n\nassert {\n  res.status: 200\n}\n\nscript:post-response {\n  const _ = require('lodash');\n  bru.setNextRequest('x');\n  bru.setVar('a', res.body.a);\n  mybru.other();\n}\n",
            ),
        ]);
        assert_eq!(
            warnings,
            [
                "bad.bru: skipped, line 2: expected \"name: value\", found \"name\"",
                "chat.bru: skipped, ws requests are not supported",
                "s.bru: the auth \"ntlm\" is not supported",
                "s.bru: a script uses require('lodash'), which is not available",
                "s.bru: a script uses bro.setNextRequest, which is not available",
                "s.bru: assertions are left out, write them as tests in a script",
                "s.bru: \"head\" uses {{process.env}}, use {{$processEnv NAME}} instead",
            ]
        );
        assert_eq!(requests["s.toml"].method, HttpMethod::Head);
        assert!(matches!(
            &requests["s.toml"].auth,
            AuthType::Unsupported { kind, .. } if kind == "ntlm"
        ));
    }

    #[test]
    fn only_a_new_or_empty_folder_is_written_to() {
        let dir = std::env::temp_dir().join(format!("broquest-bruno-{}", fastrand::u64(..)));
        let source = dir.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(source.join("bruno.json"), r#"{"name": "Shop"}"#).unwrap();
        let import = |to: &Path| import_bruno_collection(&source, to, create_empty_collection());

        let error = import(&source).unwrap_err().to_string();
        assert!(error.ends_with("is not an empty folder"), "{error}");
        assert_eq!(fs::read_dir(&source).unwrap().count(), 1);
        import(&dir.join("empty")).unwrap();
        assert!(dir.join("empty/collection.toml").exists());
        // Nothing is left of the folder it was written to first.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn what_the_user_filled_in_comes_first() {
        let environment = |name: &str, value: &str| EnvironmentToml {
            name: name.to_string(),
            variables: HashMap::from([(
                "v".to_string(),
                EnvironmentVariable {
                    value: value.to_string(),
                    secret: false,
                    temporary: false,
                },
            )]),
        };
        let toml = |name: &str, docs: Option<&str>, vars, environments| CollectionToml {
            collection: CollectionMeta {
                name: name.to_string(),
                docs: docs.map(str::to_string),
                vars,
                ..create_empty_collection().collection
            },
            environments,
        };
        let mut converted = toml(
            "Bruno",
            Some("docs"),
            vec![pair("a", "bruno", true), pair("b", "bruno", true)],
            vec![environment("dev", "bruno"), environment("prod", "bruno")],
        );
        let form = toml(
            "Mine",
            None,
            vec![pair("b", "form", true)],
            vec![environment("dev", "form")],
        );
        fill_in(&mut converted, form);
        assert_eq!(converted.collection.name, "Mine");
        assert_eq!(converted.collection.docs.as_deref(), Some("docs"));
        assert_eq!(
            converted.collection.vars,
            [pair("a", "bruno", true), pair("b", "form", true)]
        );
        assert_eq!(
            converted.environments,
            [environment("prod", "bruno"), environment("dev", "form")]
        );
    }
}
