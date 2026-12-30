use std::collections::HashMap;

use crate::domain::{AuthType, ContentType, HttpMethod, KeyValuePair, RequestData};
use serde::{Deserialize, Serialize};

/// TOML structure for collection.toml files
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CollectionToml {
    pub collection: CollectionMeta,
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "environment")]
    pub environments: Vec<EnvironmentToml>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CollectionMeta {
    pub name: String,
    pub version: String,
    #[serde(rename = "type")]
    pub collection_type: String,
    /// Markdown documentation for the collection. Rendered as a read-only
    /// preview and editable via a markdown code editor in the collection view.
    /// Maps to OpenCollection's `docs` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthType>,
    /// Collection-level variables: environment-independent key/value pairs,
    /// resolvable via `{{name}}` and accessible in scripts via
    /// `bru.getCollectionVar` / `bru.hasCollectionVar`. Persisted to disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<KeyValuePair>,
}

/// TOML structure for request .toml files
#[derive(Debug, Deserialize, Serialize)]
pub struct RequestToml {
    pub meta: RequestMeta,
    pub http: RequestHttp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthType>,
    pub script: Option<RequestScript>,
    pub headers: Option<Vec<HeaderToml>>,
    pub query: Option<Vec<QueryToml>>,
    pub body: Option<RequestBodyToml>,
    pub params: Option<RequestParams>,
    /// Request-level variables, resolvable via `{{name}}`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<KeyValuePair>,
}

/// TOML structure for request body
#[derive(Debug, Deserialize, Serialize)]
pub struct RequestBodyToml {
    pub json: Option<String>,
    pub text: Option<String>,
    pub form: Option<HashMap<String, String>>,
    pub graphql: Option<GraphQLBody>,
    pub xml: Option<String>,
}

/// TOML structure for GraphQL body
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphQLBody {
    pub query: Option<String>,
    pub variables: Option<serde_json::Value>,
}

/// TOML structure for request parameters
#[derive(Debug, Deserialize, Serialize)]
pub struct RequestParams {
    pub path: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RequestMeta {
    pub name: String,
    #[serde(rename = "type")]
    pub request_type: String,
    pub seq: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RequestHttp {
    pub method: String,
    pub url: String,
    pub auth: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RequestScript {
    #[serde(rename = "pre-request")]
    pub pre_request: Option<String>,
    #[serde(rename = "post-response")]
    pub post_response: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HeaderToml {
    pub key: String,
    pub value: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct QueryToml {
    pub key: String,
    pub value: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// TOML structure for environment files
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct EnvironmentToml {
    pub name: String,
    #[serde(default)]
    pub variables: HashMap<String, EnvironmentVariable>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct EnvironmentVariable {
    pub value: String,
    pub secret: bool,
    #[serde(default)]
    pub temporary: bool,
}

/// A secret's value lives in the OS keychain, so the collection file only
/// records that the variable exists. Its value is written empty rather than
/// left out, so versions that require the field can still read the file.
impl Serialize for EnvironmentVariable {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;

        let mut state = serializer.serialize_struct("EnvironmentVariable", 3)?;
        state.serialize_field("value", if self.secret { "" } else { &self.value })?;
        state.serialize_field("secret", &self.secret)?;
        if is_true(&self.temporary) {
            state.skip_field("temporary")?;
        } else {
            state.serialize_field("temporary", &self.temporary)?;
        }
        state.end()
    }
}

impl EnvironmentVariable {
    /// Read a credential value from secure storage using GPUI's credential system
    /// Format: broquest://collection_name/environment_name/variable_name
    pub fn read_credential(
        collection_name: &str,
        environment_name: &str,
        variable_name: &str,
        cx: &gpui::App,
    ) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let credential_path = format!(
            "broquest://{}/{}/{}",
            collection_name, environment_name, variable_name
        );

        let read_task = cx.read_credentials(&credential_path);
        smol::block_on(async {
            match read_task.await? {
                Some((_, secret_bytes)) => Ok(Some(String::from_utf8(secret_bytes)?)),
                None => Ok(None),
            }
        })
    }

    /// Write a credential value to secure storage using GPUI's credential system
    /// Format: broquest://collection_name/environment_name/variable_name
    pub fn write_credential(
        collection_name: &str,
        environment_name: &str,
        variable_name: &str,
        value: &str,
        cx: &gpui::App,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let credential_path = format!(
            "broquest://{}/{}/{}",
            collection_name, environment_name, variable_name
        );
        let write_task = cx.write_credentials(&credential_path, variable_name, value.as_bytes());
        cx.spawn(async move |_| {
            if let Err(e) = write_task.await {
                tracing::error!("Failed to write credential '{}': {}", credential_path, e);
            } else {
                tracing::info!("Successfully wrote credential '{}'", credential_path);
            }
        })
        .detach();
        Ok(())
    }

    /// Delete a credential from secure storage
    pub fn delete_credential(
        collection_name: &str,
        environment_name: &str,
        variable_name: &str,
        cx: &mut gpui::App,
    ) {
        let credential_path = format!(
            "broquest://{}/{}/{}",
            collection_name, environment_name, variable_name
        );

        let delete_task = cx.delete_credentials(&credential_path);
        cx.spawn(async move |_| {
            if let Err(e) = delete_task.await {
                tracing::error!("Failed to delete credential '{}': {}", credential_path, e);
            } else {
                tracing::info!("Successfully deleted credential '{}'", credential_path);
            }
        })
        .detach();
    }
}

/// Helper function to skip serializing temporary=true variables
pub fn is_true(value: &bool) -> bool {
    *value
}

/// Convert TOML request to internal RequestData
impl From<RequestToml> for RequestData {
    fn from(toml: RequestToml) -> Self {
        let method = match toml.http.method.to_uppercase().as_str() {
            "GET" => HttpMethod::Get,
            "POST" => HttpMethod::Post,
            "PUT" => HttpMethod::Put,
            "DELETE" => HttpMethod::Delete,
            "PATCH" => HttpMethod::Patch,
            "HEAD" => HttpMethod::Head,
            "OPTIONS" => HttpMethod::Options,
            _ => HttpMethod::Get,
        };

        // Parse headers from TOML
        let headers = toml
            .headers
            .unwrap_or_default()
            .into_iter()
            .map(|h| KeyValuePair {
                key: h.key,
                value: h.value,
                enabled: h.enabled,
            })
            .collect::<Vec<_>>();

        // Parse query params from TOML
        let query_params = toml
            .query
            .unwrap_or_default()
            .into_iter()
            .map(|q| KeyValuePair {
                key: q.key,
                value: q.value,
                enabled: q.enabled,
            })
            .collect();

        // Parse path params from TOML [params.path] section
        let path_params = if let Some(params) = toml.params {
            if let Some(path_params) = params.path {
                path_params
                    .into_iter()
                    .map(|(key, value)| KeyValuePair {
                        key,
                        value,
                        enabled: true,
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        // Extract script data
        let (pre_request_script, post_response_script) = if let Some(script) = toml.script {
            (script.pre_request, script.post_response)
        } else {
            (None, None)
        };

        // Infer body type from Content-Type header
        let content_type = headers
            .iter()
            .find(|h| h.key.to_lowercase() == "content-type" && h.enabled)
            .map(|h| ContentType::from_header(&h.value))
            .unwrap_or(ContentType::Json);
        let body_type = content_type.body_type();

        // Extract body content from [body] section based on inferred content type
        let body = match &toml.body {
            None => String::new(),
            Some(body_section) => match body_type {
                "json" => body_section.json.clone().unwrap_or_default(),
                // Multipart bodies used to be stored as json.
                "text" => body_section
                    .text
                    .clone()
                    .or_else(|| body_section.json.clone())
                    .unwrap_or_default(),
                "xml" => body_section.xml.clone().unwrap_or_default(),
                "form" => {
                    // Convert form data to URL-encoded string
                    body_section
                        .form
                        .clone()
                        .map(|form_map| {
                            form_map
                                .iter()
                                .map(|(k, v)| {
                                    format!("{}={}", urlencoding::encode(k), urlencoding::encode(v))
                                })
                                .collect::<Vec<_>>()
                                .join("&")
                        })
                        .unwrap_or_default()
                }
                "graphql" => {
                    // Convert GraphQL to JSON string
                    body_section
                        .graphql
                        .clone()
                        .map(|g| {
                            serde_json::json!({
                                "query": g.query.unwrap_or_default(),
                                "variables": g.variables.unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
                            })
                            .to_string()
                        })
                        .unwrap_or_default()
                }
                _ => String::new(),
            },
        };

        RequestData {
            name: toml.meta.name,
            method,
            url: toml.http.url,
            path_params,
            body,
            headers,
            query_params,
            auth: toml.auth.unwrap_or_default(),
            pre_request_script,
            post_response_script,
            vars: toml.vars,
            script_dialect: Default::default(),
            http_file: None,
            token_scope: String::new(),
        }
    }
}

/// Convert internal RequestData to TOML request
impl From<RequestData> for RequestToml {
    fn from(data: RequestData) -> Self {
        // Detect body type from headers before we consume headers
        let body_type = data
            .headers
            .iter()
            .find(|h| h.key.to_lowercase() == "content-type" && h.enabled)
            .map(|h| ContentType::from_header(&h.value).body_type())
            .unwrap_or("json");

        // Convert headers to TOML format
        let headers = if data.headers.is_empty() {
            None
        } else {
            Some(
                data.headers
                    .into_iter()
                    .map(|h| HeaderToml {
                        key: h.key,
                        value: h.value,
                        enabled: h.enabled,
                    })
                    .collect(),
            )
        };

        // Convert query params to TOML format
        let query = if data.query_params.is_empty() {
            None
        } else {
            Some(
                data.query_params
                    .into_iter()
                    .map(|q| QueryToml {
                        key: q.key,
                        value: q.value,
                        enabled: q.enabled,
                    })
                    .collect(),
            )
        };

        // Convert path params to TOML format
        let params = if data.path_params.is_empty() {
            None
        } else {
            let path_params: HashMap<String, String> = data
                .path_params
                .into_iter()
                .filter(|p| p.enabled && !p.key.is_empty())
                .map(|p| (p.key, p.value))
                .collect();

            if path_params.is_empty() {
                None
            } else {
                Some(RequestParams {
                    path: Some(path_params),
                })
            }
        };

        let auth = match &data.auth {
            AuthType::None => None,
            auth => Some(auth.clone()),
        };

        RequestToml {
            meta: RequestMeta {
                name: data.name,
                request_type: "http".to_string(),
                seq: "1".to_string(),
            },
            http: RequestHttp {
                method: data.method.as_str().to_string(),
                url: data.url,
                auth: data.auth.type_name().to_string(),
            },
            auth,
            script: if data.pre_request_script.is_some() || data.post_response_script.is_some() {
                Some(RequestScript {
                    pre_request: data.pre_request_script,
                    post_response: data.post_response_script,
                })
            } else {
                None
            },
            headers,
            query,
            body: if data.body.is_empty() {
                None
            } else {
                // Create body section based on detected content type
                create_body_toml(&data.body, body_type)
            },
            params,
            vars: data.vars,
        }
    }
}

/// Create RequestBodyToml based on body type
fn create_body_toml(body: &str, body_type: &str) -> Option<RequestBodyToml> {
    match body_type {
        "json" => Some(RequestBodyToml {
            json: Some(body.to_string()),
            text: None,
            form: None,
            graphql: None,
            xml: None,
        }),
        "text" => Some(RequestBodyToml {
            json: None,
            text: Some(body.to_string()),
            form: None,
            graphql: None,
            xml: None,
        }),
        "xml" => Some(RequestBodyToml {
            json: None,
            text: None,
            form: None,
            graphql: None,
            xml: Some(body.to_string()),
        }),
        "form" => {
            // Try to parse URL-encoded form data into a HashMap
            let mut form_map = HashMap::new();
            for pair in body.split('&') {
                if let Some((key, value)) = pair.split_once('=')
                    && let (Ok(decoded_key), Ok(decoded_value)) =
                        (urlencoding::decode(key), urlencoding::decode(value))
                {
                    form_map.insert(decoded_key.into_owned(), decoded_value.into_owned());
                }
            }
            Some(RequestBodyToml {
                json: None,
                text: None,
                form: Some(form_map),
                graphql: None,
                xml: None,
            })
        }
        "graphql" => {
            // Try to parse GraphQL JSON into query and variables
            if let Ok(graphql_json) = serde_json::from_str::<serde_json::Value>(body) {
                if let Some(obj) = graphql_json.as_object() {
                    Some(RequestBodyToml {
                        json: None,
                        text: None,
                        form: None,
                        graphql: Some(GraphQLBody {
                            query: obj
                                .get("query")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            variables: obj.get("variables").cloned(),
                        }),
                        xml: None,
                    })
                } else {
                    // If it's not an object, treat as plain text
                    Some(RequestBodyToml {
                        json: None,
                        text: Some(body.to_string()),
                        form: None,
                        graphql: None,
                        xml: None,
                    })
                }
            } else {
                // If parsing fails, treat as plain text
                Some(RequestBodyToml {
                    json: None,
                    text: Some(body.to_string()),
                    form: None,
                    graphql: None,
                    xml: None,
                })
            }
        }
        _ => Some(RequestBodyToml {
            json: Some(body.to_string()), // Default to JSON for unknown types
            text: None,
            form: None,
            graphql: None,
            xml: None,
        }),
    }
}

/// Result of importing a spec (OpenAPI or WSDL) into a collection.
pub struct ImportResult {
    pub environment: EnvironmentToml,
    /// Auth for the collection, used when it has none yet.
    pub auth: Option<AuthType>,
    pub groups: Vec<(String, Vec<RequestData>)>,
    pub requests: Vec<RequestData>,
}

/// Create an empty collection with default values
pub fn create_empty_collection() -> CollectionToml {
    CollectionToml {
        collection: CollectionMeta {
            name: "".to_string(),
            version: "1.0.0".to_string(),
            collection_type: "collection".to_string(),
            docs: None,
            ignore: Vec::new(),
            auth: None,
            vars: Vec::new(),
        },
        environments: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_values_stay_out_of_the_collection_file() {
        let environment = EnvironmentToml {
            name: "Staging".to_string(),
            variables: HashMap::from([
                (
                    "API_KEY".to_string(),
                    EnvironmentVariable {
                        value: "sk_live_123".to_string(),
                        secret: true,
                        temporary: false,
                    },
                ),
                (
                    "BASE_URL".to_string(),
                    EnvironmentVariable {
                        value: "https://staging.example.com".to_string(),
                        secret: false,
                        temporary: false,
                    },
                ),
            ]),
        };

        let toml_string = toml::to_string(&environment).expect("serialize");
        assert!(!toml_string.contains("sk_live_123"), "{toml_string}");
        assert!(toml_string.contains("https://staging.example.com"));

        let loaded: EnvironmentToml = toml::from_str(&toml_string).expect("deserialize");
        let api_key = &loaded.variables["API_KEY"];
        assert!(api_key.secret);
        assert_eq!(api_key.value, "");
    }

    #[test]
    fn test_serialize_empty_environments() {
        let collection = CollectionToml {
            collection: CollectionMeta {
                name: "Test Collection".to_string(),
                version: "1.0.0".to_string(),
                collection_type: "collection".to_string(),
                docs: Some("Test Description".to_string()),
                ignore: Vec::new(),
                auth: None,
                vars: Vec::new(),
            },
            environments: vec![],
        };

        let toml_string = toml::to_string(&collection).expect("Failed to serialize collection");

        // The result should NOT contain any environment section when environments is empty
        assert!(
            !toml_string.contains("environment"),
            "TOML should not contain 'environment' key when environments is empty"
        );
        assert!(
            !toml_string.contains("[environment]"),
            "TOML should not contain '[environment]' section when environments is empty"
        );

        // It should be possible to deserialize the result back
        let deserialized: CollectionToml =
            toml::from_str(&toml_string).expect("Failed to deserialize");
        assert_eq!(deserialized.environments.len(), 0);
    }

    #[test]
    fn test_serialize_non_empty_environments() {
        let collection = CollectionToml {
            collection: CollectionMeta {
                name: "Test Collection".to_string(),
                version: "1.0.0".to_string(),
                collection_type: "collection".to_string(),
                docs: Some("Test Description".to_string()),
                ignore: Vec::new(),
                auth: None,
                vars: Vec::new(),
            },
            environments: vec![EnvironmentToml {
                name: "Development".to_string(),
                variables: HashMap::new(),
            }],
        };

        let toml_string = toml::to_string(&collection).expect("Failed to serialize collection");

        // The result should contain the environment section when environments is not empty
        assert!(toml_string.contains("[[environment]]"));
        assert!(toml_string.contains("Development"));

        // It should be possible to deserialize the result back
        let deserialized: CollectionToml =
            toml::from_str(&toml_string).expect("Failed to deserialize");
        assert_eq!(deserialized.environments.len(), 1);
        assert_eq!(deserialized.environments[0].name, "Development");
    }

    #[test]
    fn test_request_toml_roundtrip_basic_auth() {
        let request = RequestData {
            name: "Test Request".to_string(),
            method: HttpMethod::Get,
            url: "https://example.com".to_string(),
            auth: AuthType::Basic(crate::domain::BasicAuth {
                username: "user".to_string(),
                password: "pass".to_string(),
            }),
            ..Default::default()
        };

        let request_toml: RequestToml = request.into();
        let toml_string = toml::to_string(&request_toml).expect("Failed to serialize");
        assert!(
            toml_string.contains("[auth]"),
            "TOML should contain [auth] section"
        );
        assert!(toml_string.contains("username = \"user\""));

        let deserialized: RequestToml =
            toml::from_str(&toml_string).expect("Failed to deserialize");
        let request_data: RequestData = deserialized.into();
        assert!(
            matches!(request_data.auth, AuthType::Basic(ref b) if b.username == "user" && b.password == "pass")
        );
    }

    #[test]
    fn test_request_toml_roundtrip_inherit_auth() {
        let request = RequestData {
            name: "Inherited Auth Request".to_string(),
            method: HttpMethod::Post,
            url: "https://example.com/api".to_string(),
            auth: AuthType::Inherit,
            ..Default::default()
        };

        let request_toml: RequestToml = request.into();
        let toml_string = toml::to_string(&request_toml).expect("Failed to serialize");
        assert!(
            toml_string.contains("[auth]"),
            "TOML should contain [auth] section for inherit"
        );
        assert!(toml_string.contains("type = \"inherit\""));

        let deserialized: RequestToml =
            toml::from_str(&toml_string).expect("Failed to deserialize");
        let request_data: RequestData = deserialized.into();
        assert!(matches!(request_data.auth, AuthType::Inherit));
    }

    #[test]
    fn test_request_toml_no_auth_defaults_to_none() {
        let toml_string = r#"
[meta]
name = "Old Request"
type = "http"
seq = "1"

[http]
method = "GET"
url = "https://example.com"
auth = "none"
"#;

        let deserialized: RequestToml = toml::from_str(toml_string).expect("Failed to deserialize");
        let request_data: RequestData = deserialized.into();
        assert!(matches!(request_data.auth, AuthType::None));
    }

    #[test]
    fn test_request_toml_roundtrip_oauth2_auth() {
        let request = RequestData {
            name: "OAuth Request".to_string(),
            method: HttpMethod::Post,
            url: "https://api.example.com".to_string(),
            auth: AuthType::OAuth2(crate::domain::OAuth2Auth {
                client_id: "my_client".to_string(),
                client_secret: "my_secret".to_string(),
                token_url: "https://auth.example.com/token".to_string(),
                scope: Some("read write".to_string()),
                extra_params: vec![KeyValuePair {
                    key: "audience".to_string(),
                    value: "https://api".to_string(),
                    enabled: true,
                }],
                pkce: true,
                header_prefix: "JWT".to_string(),
                token_to_send: crate::domain::OAuth2TokenKind::Both,
                ..Default::default()
            }),
            ..Default::default()
        };

        let request_toml: RequestToml = request.into();
        let toml_string = toml::to_string(&request_toml).expect("Failed to serialize");

        let deserialized: RequestToml =
            toml::from_str(&toml_string).expect("Failed to deserialize");
        let request_data: RequestData = deserialized.into();
        match request_data.auth {
            AuthType::OAuth2(oauth) => {
                assert_eq!(oauth.client_id, "my_client");
                assert_eq!(oauth.client_secret, "my_secret");
                assert_eq!(oauth.token_url, "https://auth.example.com/token");
                assert_eq!(oauth.scope, Some("read write".to_string()));
                assert_eq!(oauth.extra_params[0].key, "audience");
                assert!(oauth.pkce);
                assert_eq!(oauth.header_prefix, "JWT");
                assert_eq!(oauth.token_to_send, crate::domain::OAuth2TokenKind::Both);
                assert!(oauth.auto_fetch && oauth.encode_url);
            }
            _ => panic!("Expected OAuth2 auth"),
        }
    }

    #[test]
    fn test_collection_docs_roundtrip() {
        // docs present
        let with_docs = CollectionToml {
            collection: CollectionMeta {
                name: "Docced".to_string(),
                version: "1.0.0".to_string(),
                collection_type: "collection".to_string(),
                docs: Some("# Title\n\nbody".to_string()),
                ignore: Vec::new(),
                auth: None,
                vars: Vec::new(),
            },
            environments: vec![],
        };
        let toml_str = toml::to_string(&with_docs).expect("serialize");
        assert!(toml_str.contains("docs"));
        let back: CollectionToml = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(back.collection.docs.as_deref(), Some("# Title\n\nbody"));

        // docs absent (None) must not emit the field and deserialize back to None.
        let without_docs = CollectionToml {
            collection: CollectionMeta {
                docs: None,
                ..with_docs.collection.clone()
            },
            environments: vec![],
        };
        let toml_none = toml::to_string(&without_docs).expect("serialize");
        assert!(!toml_none.contains("docs"));
        let back_none: CollectionToml = toml::from_str(&toml_none).expect("deserialize");
        assert!(back_none.collection.docs.is_none());
    }
}
