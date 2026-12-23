use crate::domain::{HttpMethod, KeyValuePair, RequestData};

/// Parsed result from a cURL command
pub struct ParsedCurl {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<KeyValuePair>,
    pub body: Option<String>,
    pub basic_auth: Option<(String, String)>,
    pub is_multipart: bool,
}

/// curl options that take a value this parser has no use for. Their value is
/// skipped, so it is not taken for the URL.
const SKIPPED_WITH_VALUE: &[&str] = &[
    "-o",
    "--output",
    "-m",
    "--max-time",
    "--connect-timeout",
    "-x",
    "--proxy",
    "-U",
    "--proxy-user",
    "-w",
    "--write-out",
    "-c",
    "--cookie-jar",
    "-K",
    "--config",
    "-E",
    "--cert",
    "--cert-type",
    "--key",
    "--key-type",
    "--cacert",
    "--capath",
    "--retry",
    "--retry-delay",
    "--retry-max-time",
    "--max-redirs",
    "--resolve",
    "--connect-to",
    "--interface",
    "--limit-rate",
    "-y",
    "--speed-time",
    "-Y",
    "--speed-limit",
    "--trace",
    "--trace-ascii",
    "--stderr",
    "--dns-servers",
    "--local-port",
    "--unix-socket",
    "-D",
    "--dump-header",
];

/// Attempt to parse a string as a cURL command.
/// Returns `None` if the input does not look like a cURL command.
pub fn parse_curl(input: &str) -> Option<ParsedCurl> {
    let trimmed = input.trim();
    if !trimmed.starts_with("curl") {
        return None;
    }

    let tokens = tokenize_curl(trimmed)?;
    if tokens.is_empty() {
        return None;
    }

    let mut method: Option<HttpMethod> = None;
    let mut url: Option<String> = None;
    let mut headers: Vec<KeyValuePair> = Vec::new();
    // Every -d and -F, in order: curl joins them with `&`.
    let mut data: Vec<String> = Vec::new();
    let mut basic_auth: Option<(String, String)> = None;
    let mut is_data_get = false;
    let mut is_head = false;
    let mut is_upload = false;
    let mut is_multipart = false;
    let mut tokens = tokens.into_iter().peekable();

    // Skip "curl" itself
    tokens.next();

    let add_header = |headers: &mut Vec<KeyValuePair>, key: &str, value: String| {
        headers.push(KeyValuePair {
            key: key.to_string(),
            value,
            enabled: true,
        });
    };

    while let Some(token) = tokens.next() {
        match token.as_str() {
            "-X" | "--request" => {
                if let Some(value) = tokens.next() {
                    method = Some(parse_http_method(&value));
                }
            }
            // `-XPOST`, the method written against the flag.
            _ if token.len() > 2 && token.starts_with("-X") && !token.starts_with("--") => {
                method = Some(parse_http_method(&token[2..]));
            }
            "-H" | "--header" => {
                if let Some(value) = tokens.next()
                    && let Some((key, val)) = parse_header(&value)
                {
                    add_header(&mut headers, &key, val);
                }
            }
            "-A" | "--user-agent" => {
                if let Some(value) = tokens.next() {
                    add_header(&mut headers, "User-Agent", value);
                }
            }
            "-e" | "--referer" => {
                if let Some(value) = tokens.next() {
                    add_header(&mut headers, "Referer", value);
                }
            }
            "-b" | "--cookie" => {
                // A value without `=` names a cookie file, which is not sent.
                if let Some(value) = tokens.next()
                    && value.contains('=')
                {
                    add_header(&mut headers, "Cookie", value);
                }
            }
            "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-ascii" => {
                if let Some(value) = tokens.next() {
                    data.push(value);
                }
            }
            "--json" => {
                if let Some(value) = tokens.next() {
                    data.push(value);
                    for key in ["Content-Type", "Accept"] {
                        if !headers.iter().any(|h| h.key.eq_ignore_ascii_case(key)) {
                            add_header(&mut headers, key, "application/json".into());
                        }
                    }
                }
            }
            // The file's bytes are not imported, but the method is.
            "-T" | "--upload-file" => {
                if tokens.next().is_some() {
                    is_upload = true;
                }
            }
            "--data-urlencode" => {
                if let Some(value) = tokens.next() {
                    data.push(data_urlencode(&value));
                }
            }
            "-F" | "--form" | "--form-string" => {
                if let Some(value) = tokens.next() {
                    data.push(form_field(&value, token != "--form-string"));
                    is_multipart = true;
                    if !headers
                        .iter()
                        .any(|h| h.key.eq_ignore_ascii_case("content-type"))
                    {
                        add_header(&mut headers, "Content-Type", "multipart/form-data".into());
                    }
                }
            }
            "-u" | "--user" => {
                if let Some(value) = tokens.next() {
                    if let Some((user, pass)) = value.split_once(':') {
                        basic_auth = Some((user.to_string(), pass.to_string()));
                    } else {
                        basic_auth = Some((value, String::new()));
                    }
                }
            }
            "--url" => {
                if let Some(value) = tokens.next() {
                    url = Some(value);
                }
            }
            "-G" | "--get" => {
                is_data_get = true;
            }
            "-I" | "--head" => {
                is_head = true;
            }
            flag if SKIPPED_WITH_VALUE.contains(&flag) => {
                tokens.next();
            }
            _ => {
                // Positional argument: treat as URL if we haven't seen one
                if !token.starts_with('-') && url.is_none() {
                    url = Some(token);
                }
            }
        }
    }

    let mut url = url?;
    let data = (!data.is_empty()).then(|| data.join("&"));

    // With -G the data goes in the query, and the request is a GET.
    let body = if is_data_get {
        if let Some(data) = data {
            let fragment_start = url.find('#').unwrap_or(url.len());
            let separator = match url[..fragment_start].find('?') {
                None => "?",
                Some(_) if url[..fragment_start].ends_with(['?', '&']) => "",
                Some(_) => "&",
            };
            url.insert_str(fragment_start, &format!("{separator}{data}"));
        }
        None
    } else {
        data
    };

    let method = match method {
        Some(method) => method,
        None if is_head => HttpMethod::Head,
        None if is_upload => HttpMethod::Put,
        None if is_data_get => HttpMethod::Get,
        None if body.is_some() => HttpMethod::Post,
        None => HttpMethod::Get,
    };

    Some(ParsedCurl {
        method,
        url,
        headers,
        body,
        basic_auth,
        is_multipart,
    })
}

/// A `-F name=content` field as a `name=value` pair of the form body, which
/// joins fields with `&`: text is percent encoded, so an `&` in it stays in
/// its field. A file field stays `name=@path`, without the `;type=` and
/// other options curl reads after it. `--form-string` text has no options.
fn form_field(field: &str, with_options: bool) -> String {
    let (name, content) = field.split_once('=').unwrap_or((field, ""));
    let name = crate::domain::encode_keeping_variables(name);
    if with_options && (content.starts_with('@') || content.starts_with('<')) {
        let path = content.split(';').next().unwrap_or(content);
        return format!("{name}={path}");
    }
    let content = if with_options {
        content.split(";type=").next().unwrap_or(content)
    } else {
        content
    };
    format!(
        "{name}={}",
        crate::domain::encode_keeping_variables(content)
    )
}

/// A `--data-urlencode` value as curl sends it, split at its first `=` or
/// `@`: `name=content` encodes only the content, `=content` and `content`
/// encode it all. `@file` and `name@file`, which curl reads from disk, stay
/// as written.
fn data_urlencode(value: &str) -> String {
    match value.find(['=', '@']) {
        Some(at) if value[at..].starts_with('@') => value.to_string(),
        Some(0) => urlencoding::encode(&value[1..]).into_owned(),
        Some(at) => format!("{}={}", &value[..at], urlencoding::encode(&value[at + 1..])),
        None => urlencoding::encode(value).into_owned(),
    }
}

/// Serialize a RequestData into a cURL command string
pub fn to_curl(request_data: &RequestData) -> String {
    let mut parts = Vec::new();
    parts.push("curl".to_string());
    parts.push(format!("-X {}", request_data.method.as_str()));

    // Add headers (only enabled ones)
    for header in &request_data.headers {
        if header.enabled && !header.key.is_empty() {
            parts.push(format!(
                "-H '{}: {}'",
                escape_single_quotes(&header.key),
                escape_single_quotes(&header.value)
            ));
        }
    }

    if request_data.sends_body() {
        parts.push(format!("-d '{}'", escape_single_quotes(&request_data.body)));
    }

    // The editor keeps the query in `query_params`, not in the URL, and
    // leaves `{{variables}}` to be resolved, so they stay as written.
    let url =
        crate::domain::join_query_keeping_variables(&request_data.url, &request_data.query_params);
    parts.push(format!("'{}'", escape_single_quotes(&url)));

    parts.join(" \\\n  ")
}

fn parse_http_method(s: &str) -> HttpMethod {
    match s.to_uppercase().as_str() {
        "GET" => HttpMethod::Get,
        "POST" => HttpMethod::Post,
        "PUT" => HttpMethod::Put,
        "DELETE" => HttpMethod::Delete,
        "PATCH" => HttpMethod::Patch,
        "HEAD" => HttpMethod::Head,
        "OPTIONS" => HttpMethod::Options,
        _ => HttpMethod::Get,
    }
}

fn parse_header(value: &str) -> Option<(String, String)> {
    let (key, val) = value.split_once(':')?;
    Some((key.trim().to_string(), val.trim().to_string()))
}

fn escape_single_quotes(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// Tokenize a cURL command, handling single quotes, double quotes,
/// and backslash-escaped newlines.
fn tokenize_curl(input: &str) -> Option<Vec<String>> {
    let input = input.replace("\\\n", " ").replace("\\\r\n", " ");
    let mut tokens = Vec::new();
    let mut current = String::new();
    // A quoted empty string, as in `-d ''`, is a token too.
    let mut quoted = false;
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        match ch {
            ' ' | '\t' => {
                if !current.is_empty() || quoted {
                    tokens.push(std::mem::take(&mut current));
                    quoted = false;
                }
                chars.next();
            }
            '\'' => {
                quoted = true;
                chars.next();
                while let Some(&c) = chars.peek() {
                    if c == '\'' {
                        chars.next();
                        break;
                    }
                    current.push(chars.next()?);
                }
            }
            '"' => {
                quoted = true;
                chars.next();
                while let Some(&c) = chars.peek() {
                    if c == '"' {
                        chars.next();
                        break;
                    }
                    if c == '\\' {
                        chars.next();
                        let escaped = chars.next()?;
                        current.push(match escaped {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            _ => escaped,
                        });
                    } else {
                        current.push(chars.next()?);
                    }
                }
            }
            '$' => {
                // Variable reference: capture until whitespace
                current.push(chars.next()?);
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric()
                        || c == '_'
                        || c == '{'
                        || c == '}'
                        || c == '('
                        || c == ')'
                    {
                        current.push(chars.next()?);
                    } else {
                        break;
                    }
                }
            }
            _ => {
                current.push(chars.next()?);
            }
        }
    }

    if !current.is_empty() || quoted {
        tokens.push(current);
    }

    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_get() {
        let result = parse_curl("curl https://example.com").unwrap();
        assert_eq!(result.method, HttpMethod::Get);
        assert_eq!(result.url, "https://example.com");
        assert!(result.headers.is_empty());
        assert!(result.body.is_none());
    }

    #[test]
    fn test_parse_post_with_headers_and_body() {
        let result = parse_curl(
            r#"curl -X POST https://api.example.com/users \
               -H 'Content-Type: application/json' \
               -H 'Authorization: Bearer token123' \
               -d '{"name": "John"}'"#,
        )
        .unwrap();
        assert_eq!(result.method, HttpMethod::Post);
        assert_eq!(result.url, "https://api.example.com/users");
        assert_eq!(result.headers.len(), 2);
        assert_eq!(result.headers[0].key, "Content-Type");
        assert_eq!(result.headers[0].value, "application/json");
        assert_eq!(result.body.unwrap(), r#"{"name": "John"}"#);
    }

    #[test]
    fn test_parse_basic_auth() {
        let result = parse_curl("curl -u user:pass https://example.com").unwrap();
        assert_eq!(
            result.basic_auth,
            Some(("user".to_string(), "pass".to_string()))
        );
    }

    #[test]
    fn test_parse_patch() {
        let result = parse_curl("curl -X PATCH https://example.com/resource -d 'updated'").unwrap();
        assert_eq!(result.method, HttpMethod::Patch);
        assert_eq!(result.body.unwrap(), "updated");
    }

    #[test]
    fn test_parse_with_double_quotes() {
        let result = parse_curl(
            r#"curl -X POST "https://example.com" -H "Content-Type: application/json" -d "{\"key\": \"value\""}"#,
        ).unwrap();
        assert_eq!(result.method, HttpMethod::Post);
        assert_eq!(result.url, "https://example.com");
        assert_eq!(result.body.unwrap(), r#"{"key": "value"}"#);
    }

    #[test]
    fn test_parse_implicit_post_with_data() {
        let result = parse_curl("curl -d 'hello' https://example.com").unwrap();
        assert_eq!(result.method, HttpMethod::Post);
        assert_eq!(result.body.unwrap(), "hello");
    }

    #[test]
    fn test_parse_get_with_data_flag() {
        let result =
            parse_curl("curl -G -d 'q=test' -d page=2 https://example.com/search?lang=en").unwrap();
        assert_eq!(result.method, HttpMethod::Get);
        assert_eq!(
            result.url,
            "https://example.com/search?lang=en&q=test&page=2"
        );
        assert!(result.body.is_none());
    }

    #[test]
    fn repeated_data_flags_are_joined_as_curl_sends_them() {
        let result = parse_curl(
            "curl https://example.com -d a=1 --data-raw b=2 --data-urlencode 'msg=hi there'",
        )
        .unwrap();
        assert_eq!(result.method, HttpMethod::Post);
        assert_eq!(result.body.unwrap(), "a=1&b=2&msg=hi%20there");
    }

    #[test]
    fn every_form_field_is_kept() {
        let result =
            parse_curl("curl -F name=kestrel -F file=@photo.jpg https://example.com/up").unwrap();
        assert!(result.is_multipart);
        assert_eq!(result.method, HttpMethod::Post);
        assert_eq!(result.body.unwrap(), "name=kestrel&file=@photo.jpg");
    }

    #[test]
    fn values_of_other_flags_are_not_taken_for_the_url() {
        let result = parse_curl(
            "curl -A 'Mozilla/5.0' -o out.json -b 'session=abc' -e https://ref.example \
             --max-time 10 https://example.com/data",
        )
        .unwrap();
        assert_eq!(result.url, "https://example.com/data");
        let header = |key: &str| {
            result
                .headers
                .iter()
                .find(|h| h.key == key)
                .map(|h| h.value.as_str())
        };
        assert_eq!(header("User-Agent"), Some("Mozilla/5.0"));
        assert_eq!(header("Cookie"), Some("session=abc"));
        assert_eq!(header("Referer"), Some("https://ref.example"));
    }

    #[test]
    fn form_fields_keep_an_ampersand_and_drop_curl_options() {
        let result = parse_curl(
            "curl -F 'note=a&b' -F 'file=@a.png;type=image/png' --form-string 'raw=x;type=y' https://e.com",
        )
        .unwrap();
        assert_eq!(
            result.body.unwrap(),
            "note=a%26b&file=@a.png&raw=x%3Btype%3Dy"
        );
    }

    #[test]
    fn json_upload_and_dump_header_flags() {
        let json = parse_curl(r#"curl --json '{"a":1}' https://x/y"#).unwrap();
        assert_eq!(json.url, "https://x/y");
        assert_eq!(json.method, HttpMethod::Post);
        assert_eq!(json.body.as_deref(), Some(r#"{"a":1}"#));
        assert!(
            json.headers
                .iter()
                .any(|h| h.key == "Content-Type" && h.value == "application/json")
        );

        let upload = parse_curl("curl -T up.bin https://x/y").unwrap();
        assert_eq!(upload.url, "https://x/y");
        assert_eq!(upload.method, HttpMethod::Put);

        let dump = parse_curl("curl -D headers.txt https://x/y").unwrap();
        assert_eq!(dump.url, "https://x/y");
    }

    #[test]
    fn empty_quoted_data_is_a_value() {
        let result = parse_curl("curl -d '' https://x/y").unwrap();
        assert_eq!(result.url, "https://x/y");
        assert_eq!(result.method, HttpMethod::Post);
    }

    #[test]
    fn head_and_joined_method_flags() {
        assert_eq!(
            parse_curl("curl -I https://example.com").unwrap().method,
            HttpMethod::Head
        );
        assert_eq!(
            parse_curl("curl -XDELETE https://example.com/1")
                .unwrap()
                .method,
            HttpMethod::Delete
        );
    }

    #[test]
    fn to_curl_keeps_the_query_and_delete_bodies() {
        let request = RequestData {
            method: HttpMethod::Delete,
            url: "https://api.example.com/items".to_string(),
            query_params: vec![
                KeyValuePair {
                    key: "id".to_string(),
                    value: "a b".to_string(),
                    enabled: true,
                },
                KeyValuePair {
                    key: "off".to_string(),
                    value: "1".to_string(),
                    enabled: false,
                },
            ],
            body: r#"{"force":true}"#.to_string(),
            ..Default::default()
        };
        let curl = to_curl(&request);
        assert!(
            curl.contains("'https://api.example.com/items?id=a%20b'"),
            "{curl}"
        );

        let with_variable = RequestData {
            url: "{{base}}/items".to_string(),
            query_params: vec![KeyValuePair {
                key: "id".to_string(),
                value: "{{id}}".to_string(),
                enabled: true,
            }],
            ..Default::default()
        };
        assert!(to_curl(&with_variable).contains("'{{base}}/items?id={{id}}'"));
        assert!(curl.contains(r#"-d '{"force":true}'"#), "{curl}");
    }

    #[test]
    fn test_parse_ignores_unknown_flags() {
        let result = parse_curl("curl -s -k -L https://example.com").unwrap();
        assert_eq!(result.method, HttpMethod::Get);
        assert_eq!(result.url, "https://example.com");
    }

    #[test]
    fn test_not_curl_returns_none() {
        assert!(parse_curl("https://example.com").is_none());
        assert!(parse_curl("").is_none());
    }

    #[test]
    fn test_to_curl_simple() {
        let request = RequestData {
            name: "Test".to_string(),
            method: HttpMethod::Post,
            url: "https://api.example.com/users".to_string(),
            headers: vec![KeyValuePair {
                key: "Content-Type".to_string(),
                value: "application/json".to_string(),
                enabled: true,
            }],
            body: r#"{"name": "John"}"#.to_string(),
            ..Default::default()
        };
        let curl = to_curl(&request);
        assert!(curl.contains("curl"));
        assert!(curl.contains("-X POST"));
        assert!(curl.contains("-H 'Content-Type: application/json'"));
        assert!(curl.contains("-d '{\"name\": \"John\"}'"));
        assert!(curl.contains("'https://api.example.com/users'"));
    }

    #[test]
    fn test_to_curl_skips_disabled_headers() {
        let request = RequestData {
            name: "Test".to_string(),
            method: HttpMethod::Get,
            url: "https://example.com".to_string(),
            headers: vec![
                KeyValuePair {
                    key: "Accept".to_string(),
                    value: "application/json".to_string(),
                    enabled: true,
                },
                KeyValuePair {
                    key: "X-Disabled".to_string(),
                    value: "true".to_string(),
                    enabled: false,
                },
            ],
            ..Default::default()
        };
        let curl = to_curl(&request);
        assert!(curl.contains("-H 'Accept: application/json'"));
        assert!(!curl.contains("X-Disabled"));
    }

    #[test]
    fn test_roundtrip() {
        let original = "curl -X PUT https://api.example.com/items/1 -H 'Content-Type: application/json' -d '{\"name\": \"test\"}'";
        let parsed = parse_curl(original).unwrap();
        let request = RequestData {
            name: String::new(),
            method: parsed.method,
            url: parsed.url,
            headers: parsed.headers,
            body: parsed.body.unwrap_or_default(),
            ..Default::default()
        };
        let curl_output = to_curl(&request);
        let reparsed = parse_curl(&curl_output).unwrap();
        assert_eq!(reparsed.method, HttpMethod::Put);
        assert_eq!(reparsed.url, "https://api.example.com/items/1");
    }
}
