use anyhow::{Context as _, Result};
use gpui::Global;
use std::collections::HashMap;
use std::time::Duration;

use crate::domain::{
    AuthType, EncodedBody, HttpMethod, JwtAuth, KeyValuePair, OAuth2Auth, OAuth2GrantType,
    OAuth2TokenKind, RequestData, ResponseData,
};
use crate::environments::EnvironmentResolver;
use crate::scripting::{ScriptExecutionService, ScriptNotification, VariableStore};

use super::auth_shorthand;
use super::body_files;
use super::dotenv;
use super::encoding;
use super::is_token_expired;
use super::jwt;
use super::oauth2::{self, CachedToken, TokenCache};

/// What an OAuth2 token is wanted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenNeed {
    /// Sending a request: the cached token, else a refreshed or new one as
    /// the settings allow.
    Send,
    /// The server answered 401: refresh or fetch, whatever is cached.
    Rejected,
    /// The Get token button: always a new one.
    New,
}

/// The variables OAuth2 settings are resolved with outside of sending.
#[derive(Debug, Clone, Default)]
pub struct AuthVariables {
    pub runtime: HashMap<String, String>,
    pub collection: HashMap<String, String>,
    pub variables: HashMap<String, String>,
    pub secrets: HashMap<String, String>,
}

/// Flatten a JSON value to its broquest string representation for `{{}}`
/// template resolution: strings are used verbatim; other JSON values are
/// serialized compactly (so objects/arrays become valid JSON strings, and
/// numbers/bools become their string form).
fn value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Well-defined error type for HTTP requests
#[derive(Debug, Clone)]
pub struct HttpError {
    pub summary: String,
    pub details: String,
    /// Toasts the scripts asked for before the request failed.
    pub notifications: Vec<ScriptNotification>,
}

impl std::error::Error for HttpError {}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.details)
    }
}

impl HttpError {
    pub fn new(summary: impl Into<String>, details: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            details: details.into(),
            notifications: Vec::new(),
        }
    }

    fn from_reqwest_error(e: &reqwest::Error) -> Self {
        if e.is_timeout() {
            Self::new("Request timed out", format!("Request timed out - {}", e))
        } else if e.is_connect() {
            Self::new(
                "Request failed: couldn't connect",
                format!("Connection failed - {}", e),
            )
        } else if e.is_request() {
            Self::new("Request failed", format!("Request setup error - {}", e))
        } else if e.is_body() {
            Self::new("Request failed", format!("Request body error - {}", e))
        } else if e.is_decode() {
            Self::new("Request failed", format!("Response decode error - {}", e))
        } else {
            Self::new("Request failed", e.to_string())
        }
    }
}

/// Global HTTP client service for sending API requests
#[derive(Clone)]
#[allow(dead_code)]
pub struct HttpClientService {
    client: reqwest::Client,
    /// Like `client`, but does not follow redirects.
    no_redirect_client: reqwest::Client,
    timeout: Duration,
    environment_resolver: EnvironmentResolver,
    script_execution_service: ScriptExecutionService,
    /// OAuth2 tokens, kept while the app runs.
    tokens: TokenCache,
    /// URLs to open in the browser, sent to the app.
    open_urls: smol::channel::Sender<String>,
    opened_urls: smol::channel::Receiver<String>,
}

impl Global for HttpClientService {}

impl HttpClientService {
    pub fn new(timeout_seconds: u32) -> Result<Self> {
        let timeout_duration = Duration::from_secs(timeout_seconds as u64);
        let client = Self::build_client(timeout_duration)?;
        let no_redirect_client = Self::build_no_redirect_client(timeout_duration)?;
        let script_execution_service =
            ScriptExecutionService::new().context("Failed to create script execution service")?;

        let (open_urls, opened_urls) = smol::channel::unbounded();

        Ok(Self {
            client,
            no_redirect_client,
            timeout: timeout_duration,
            environment_resolver: EnvironmentResolver::new(),
            script_execution_service,
            tokens: TokenCache::default(),
            open_urls,
            opened_urls,
        })
    }

    /// Build a reqwest client with the shared timeout and user-agent.
    fn build_client(timeout: Duration) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(format!("broquest/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("Failed to create HTTP client")
    }

    fn build_no_redirect_client(timeout: Duration) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(format!("broquest/{}", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Failed to create HTTP client")
    }

    pub fn set_timeout(&mut self, seconds: u32) {
        let timeout_duration = Duration::from_secs(seconds as u64);
        // Keep the existing client if rebuilding fails rather than crashing.
        match Self::build_client(timeout_duration)
            .and_then(|client| Ok((client, Self::build_no_redirect_client(timeout_duration)?)))
        {
            Ok((client, no_redirect_client)) => {
                self.client = client;
                self.no_redirect_client = no_redirect_client;
                self.timeout = timeout_duration;
            }
            Err(e) => {
                tracing::error!("Failed to rebuild HTTP client on timeout change: {}", e);
            }
        }
    }

    /// Get the global HTTP client instance
    pub fn global(cx: &gpui::App) -> &Self {
        cx.global::<Self>()
    }

    pub fn global_mut(cx: &mut gpui::App) -> &mut Self {
        cx.global_mut::<Self>()
    }

    /// URLs the app should open in the browser, for the authorization code
    /// flow.
    pub fn url_requests(&self) -> smol::channel::Receiver<String> {
        self.opened_urls.clone()
    }

    /// Make sure `oauth` carries a token, from the cache, a refresh or a new
    /// fetch, as `need` and the settings allow. Returns whether a token was
    /// fetched or refreshed now.
    pub async fn ensure_oauth2_token(
        &self,
        oauth: &mut OAuth2Auth,
        scope: &str,
        need: TokenNeed,
    ) -> Result<bool, HttpError> {
        if !oauth2::can_fetch(oauth) {
            if need == TokenNeed::New {
                return Err(match oauth.grant_type {
                    OAuth2GrantType::Password => HttpError::new(
                        "Password grant not supported",
                        "Use client credentials or authorization code flow",
                    ),
                    _ => HttpError::new(
                        "OAuth2 token URL missing",
                        "Set the token URL to fetch a token",
                    ),
                });
            }
            // Only a token set by hand, if any.
            return Ok(false);
        }

        // A token set by hand in the settings.
        if need == TokenNeed::Send
            && oauth.access_token.is_some()
            && !is_token_expired(oauth.expires_at, true)
        {
            return Ok(false);
        }

        let key = oauth2::cache_key(scope, oauth);
        let cached = self.tokens.get(&key);
        if need == TokenNeed::Send
            && let Some(token) = &cached
            && !token.is_expired()
        {
            token.apply(oauth);
            return Ok(false);
        }

        if need != TokenNeed::New
            && oauth.auto_refresh
            && let Some(refresh) = cached.as_ref().and_then(|t| t.refresh_token.clone())
        {
            match oauth2::refresh_token(&self.client, oauth, &refresh).await {
                Ok(response) => {
                    let token = CachedToken::from_response(response, Some(refresh));
                    token.apply(oauth);
                    self.tokens.insert(key, token);
                    return Ok(true);
                }
                Err(e) => tracing::warn!("OAuth2 refresh failed, fetching a new token: {}", e),
            }
        }

        if need != TokenNeed::New && !oauth.auto_fetch {
            if cached.is_some() {
                self.tokens.remove(&key);
            }
            oauth.access_token = None;
            oauth.id_token = None;
            return Ok(false);
        }

        let response = match oauth.grant_type {
            OAuth2GrantType::AuthorizationCode => self.authorize(oauth).await?,
            _ => oauth2::fetch_client_credentials_token(&self.client, oauth).await?,
        };
        let token = CachedToken::from_response(response, None);
        token.apply(oauth);
        self.tokens.insert(key, token);
        Ok(true)
    }

    /// The authorization code flow: open the browser at the authorization
    /// URL, wait for the redirect and trade its code for a token.
    async fn authorize(&self, oauth: &OAuth2Auth) -> Result<oauth2::TokenResponse, HttpError> {
        let authorize_url = oauth
            .authorize_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                HttpError::new(
                    "OAuth2 authorization URL missing",
                    "Authorization URL is required for authorization code flow",
                )
            })?;

        let server = oauth2::CallbackServer::bind(oauth.redirect_url.as_deref()).await?;
        let redirect_uri = server.redirect_uri.clone();
        let state = oauth2::state_for(oauth);
        let pkce = oauth.pkce.then(oauth2::Pkce::new);
        let url = oauth2::build_authorization_url(
            &authorize_url,
            oauth,
            &redirect_uri,
            &state,
            pkce.as_ref().map(|p| p.challenge.as_str()),
        );

        tracing::info!("Opening the OAuth2 authorization URL: {}", url);
        self.open_urls.try_send(url).ok();

        let code = server
            .wait_for_code(&state, oauth2::AUTHORIZATION_TIMEOUT)
            .await?;
        oauth2::exchange_auth_code(
            &self.client,
            oauth,
            &code,
            &redirect_uri,
            pkce.as_ref().map(|p| p.verifier.as_str()),
        )
        .await
    }

    /// Resolve the variables in OAuth2 settings, as sending would.
    pub fn resolve_oauth2(&self, oauth: &OAuth2Auth, vars: &AuthVariables) -> OAuth2Auth {
        match self.environment_resolver.resolve_auth(
            &AuthType::OAuth2(oauth.clone()),
            &vars.runtime,
            &vars.collection,
            &vars.variables,
            &vars.secrets,
        ) {
            AuthType::OAuth2(resolved) => resolved,
            _ => oauth.clone(),
        }
    }

    /// Fetch a new token for resolved settings and cache it, for the Get
    /// token button.
    pub async fn fetch_oauth2_token(
        &self,
        mut oauth: OAuth2Auth,
        scope: &str,
    ) -> Result<CachedToken, HttpError> {
        self.ensure_oauth2_token(&mut oauth, scope, TokenNeed::New)
            .await?;
        self.tokens
            .get(&oauth2::cache_key(scope, &oauth))
            .ok_or_else(|| HttpError::new("OAuth2 token missing", "No token was cached"))
    }

    /// Forget the cached token of resolved settings. Returns whether there
    /// was one.
    pub fn clear_oauth2_token(&self, oauth: &OAuth2Auth, scope: &str) -> bool {
        self.tokens
            .remove(&oauth2::cache_key(scope, oauth))
            .is_some()
    }

    /// Drop a request's OAuth2 token, as `bro.resetOAuth2Token()` asks.
    fn forget_oauth2_token(&self, auth: &mut AuthType, scope: &str) {
        if let AuthType::OAuth2(oauth) = auth {
            self.tokens.remove(&oauth2::cache_key(scope, oauth));
            oauth.access_token = None;
            oauth.id_token = None;
            oauth.refresh_token = None;
            oauth.expires_at = None;
        }
    }

    /// Ensure JWT has a valid access token, fetching if necessary
    pub async fn ensure_jwt_token(&self, jwt: &mut JwtAuth) -> Result<(), HttpError> {
        if !jwt::is_jwt_token_expired(jwt) {
            return Ok(());
        }

        let token = jwt::fetch_jwt_token(&self.client, jwt).await?;
        jwt.access_token = Some(token.access_token);
        jwt.token_type = token.token_type;
        jwt.expires_at = token.expires_at;

        Ok(())
    }

    /// Ensure all auth tokens are valid, fetching/refreshing if necessary.
    /// Returns whether an OAuth2 token was fetched or refreshed now.
    pub async fn ensure_auth_tokens(
        &self,
        auth: &mut crate::domain::AuthType,
        scope: &str,
    ) -> Result<bool, HttpError> {
        use crate::domain::AuthType;

        match auth {
            AuthType::OAuth2(oauth) => {
                return self
                    .ensure_oauth2_token(oauth, scope, TokenNeed::Send)
                    .await;
            }
            AuthType::Jwt(jwt)
                // Only try to fetch if login_url is configured
                if !jwt.login_url.is_empty() => {
                    self.ensure_jwt_token(jwt).await?;
                }
            _ => {}
        }

        Ok(false)
    }

    pub async fn send_request(
        &self,
        request_data: RequestData,
        variables: Option<HashMap<String, String>>,
        secrets: Option<HashMap<String, String>>,
        runtime_vars: Option<HashMap<String, serde_json::Value>>,
        collection_vars: Option<HashMap<String, String>>,
    ) -> std::result::Result<(ResponseData, VariableStore), HttpError> {
        let variable_store = VariableStore::new();
        match self
            .send_request_internal(
                request_data,
                variables,
                secrets,
                runtime_vars,
                collection_vars,
                variable_store.clone(),
            )
            .await
        {
            Ok(response) => Ok((response, variable_store)),
            // A script can ask for a toast and the request still fail.
            Err(mut error) => {
                error.notifications = variable_store.take_notifications();
                Err(error)
            }
        }
    }

    async fn send_request_internal(
        &self,
        mut request_data: RequestData,
        variables: Option<HashMap<String, String>>,
        secrets: Option<HashMap<String, String>>,
        runtime_vars: Option<HashMap<String, serde_json::Value>>,
        collection_vars: Option<HashMap<String, String>>,
        variable_store: VariableStore,
    ) -> std::result::Result<ResponseData, HttpError> {
        let start_time = std::time::Instant::now();

        // `<@ file` body lines of .http requests bring in a file whose
        // variables are resolved along with the rest of the request.
        // `{{$dotenv NAME}}` reads the `.env` file beside the .http file.
        let dotenv_values = request_data
            .http_file
            .as_ref()
            .map(|options| dotenv::load(&options.dir))
            .unwrap_or_default();
        if let Some(options) = &request_data.http_file {
            request_data.body = body_files::expand_text_refs(&request_data.body, &options.dir);
            dotenv::expand_request(&mut request_data, &dotenv_values);
        }

        // Seed the read-only collection variable bucket (bru.getCollectionVar).
        if let Some(cv) = &collection_vars {
            let map = cv
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect();
            variable_store.set_collection_vars(map);
        }

        // Seed runtime vars from the collection's session store so bru.getVar
        // sees values set by earlier requests in the same run.
        if let Some(rv) = &runtime_vars {
            for (name, value) in rv {
                variable_store.set_var(name, value.clone());
            }
        }

        // Flatten runtime vars to strings for {{}} template resolution.
        let runtime_str: HashMap<String, String> = runtime_vars
            .as_ref()
            .map(|rv| {
                rv.iter()
                    .map(|(k, v)| (k.clone(), value_to_string(v)))
                    .collect()
            })
            .unwrap_or_default();
        let mut collection_str: HashMap<String, String> = collection_vars.unwrap_or_default();

        // Request-level variables: seed the store for bru.getRequestVar and fold
        // into the resolution map (request overrides collection) so {{name}}
        // resolves. Precedence: runtime > request > collection > env.
        let request_vars_map: HashMap<String, String> = request_data
            .vars
            .iter()
            .filter(|v| v.enabled && !v.key.is_empty())
            .map(|v| (v.key.clone(), v.value.clone()))
            .collect();
        if !request_vars_map.is_empty() {
            variable_store.set_request_vars(
                request_vars_map
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect(),
            );
            for (k, v) in &request_vars_map {
                collection_str.insert(k.clone(), v.clone());
            }
        }

        // Initialize variable store with environment data if provided
        let has_environment = variables.is_some() && secrets.is_some();
        let mut variables = variables.unwrap_or_default();
        if !dotenv_values.is_empty() {
            for value in variables.values_mut() {
                *value = dotenv::expand(value, &dotenv_values);
            }
        }
        let secrets = secrets.unwrap_or_default();
        if has_environment {
            tracing::info!(
                "Loaded {} variables and {} secrets for request",
                variables.len(),
                secrets.len()
            );

            // Initialize variable store with environment data
            variable_store.initialize_with_env(&variables, &secrets);

            // Resolve variables in request data using EnvironmentResolver.
            // Precedence: runtime > collection > env > secret.
            request_data = self.environment_resolver.resolve_request_data(
                request_data,
                &runtime_str,
                &collection_str,
                &variables,
                &secrets,
            );

            tracing::info!("URL after environment substitution: {}", request_data.url);
        } else {
            // No environment selected, but runtime/collection vars may still apply.
            if !runtime_str.is_empty() || !collection_str.is_empty() {
                let empty = HashMap::new();
                request_data = self.environment_resolver.resolve_request_data(
                    request_data,
                    &runtime_str,
                    &collection_str,
                    &empty,
                    &empty,
                );
                tracing::info!("URL after variable substitution: {}", request_data.url);
            }
        }

        tracing::info!(
            "Sending {} request to {}",
            request_data.method.as_str(),
            request_data.url
        );

        // Execute pre-request script if present
        if let Some(pre_request_script) = request_data.pre_request_script.clone() {
            tracing::info!("Executing pre-request script");
            if let Err(e) = self.script_execution_service.execute_pre_request_script(
                &pre_request_script,
                &mut request_data,
                &variable_store,
            ) {
                tracing::error!("Failed to execute pre-request script: {}", e);
                return Err(HttpError::new(
                    "Pre-request script execution failed",
                    format!("Pre-request script execution failed: {}", e),
                ));
            }

            if variable_store.take_oauth2_reset() {
                self.forget_oauth2_token(&mut request_data.auth, &request_data.token_scope);
            }

            // Variables the script set can fill placeholders that were still
            // unresolved, as in `request.variables.set("nonce", ...)`.
            let runtime_after: HashMap<String, String> = variable_store
                .get_all_vars()
                .iter()
                .map(|(k, v)| (k.clone(), value_to_string(v)))
                .collect();
            request_data = self.environment_resolver.resolve_request_data(
                request_data,
                &runtime_after,
                &collection_str,
                &variables,
                &secrets,
            );
        }

        // `Authorization: Basic user password` and friends in .http files.
        if request_data.http_file.is_some() {
            auth_shorthand::apply(&mut request_data);
        }

        // Ensure auth tokens are valid (fetch/refresh if needed)
        let token_scope = request_data.token_scope.clone();
        let fetched_token = self
            .ensure_auth_tokens(&mut request_data.auth, &token_scope)
            .await?;
        let auth_after = request_data.auth.clone();

        // `>> file` lines of .http requests, with variables resolved.
        let response_files: Vec<(std::path::PathBuf, bool)> = request_data
            .http_file
            .as_ref()
            .map(|options| {
                let runtime_now: HashMap<String, String> = variable_store
                    .get_all_vars()
                    .iter()
                    .map(|(k, v)| (k.clone(), value_to_string(v)))
                    .collect();
                options
                    .response_files
                    .iter()
                    .map(|file| {
                        let path = self.environment_resolver.resolve_string(
                            &file.path,
                            &runtime_now,
                            &collection_str,
                            &variables,
                            &secrets,
                        );
                        (options.dir.join(path), file.overwrite)
                    })
                    .collect()
            })
            .unwrap_or_default();

        // For digest auth, use challenge-response flow
        let result = if matches!(&request_data.auth, AuthType::Digest(_)) {
            self.send_with_digest_auth(request_data, start_time, variable_store)
                .await?
        } else {
            // Standard request flow for non-digest auth
            let (request_builder, mut request_headers) =
                self.build_request_builder(&request_data, None);
            let mut response = self.execute_request(request_builder).await?;

            // A rejected OAuth2 token gets refreshed or fetched again, once.
            if response.status() == reqwest::StatusCode::UNAUTHORIZED
                && !fetched_token
                && let AuthType::OAuth2(oauth) = &mut request_data.auth
                && (oauth.auto_fetch || oauth.auto_refresh)
                && oauth2::can_fetch(oauth)
            {
                match self
                    .ensure_oauth2_token(oauth, &token_scope, TokenNeed::Rejected)
                    .await
                {
                    Ok(true) => {
                        tracing::info!("Got 401, sending again with a new OAuth2 token");
                        let (request_builder, headers) =
                            self.build_request_builder(&request_data, None);
                        request_headers = headers;
                        response = self.execute_request(request_builder).await?;
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!("Could not get a new OAuth2 token: {}", e),
                }
            }

            self.process_response(
                response,
                request_data,
                request_headers,
                start_time,
                variable_store,
            )
            .await?
        };

        let (response, variable_store) = result;
        if variable_store.take_oauth2_reset() {
            let mut auth = auth_after;
            self.forget_oauth2_token(&mut auth, &token_scope);
        }
        for (path, overwrite) in response_files {
            save_response_file(&response, &path, overwrite);
        }
        Ok(response)
    }

    /// Send request with digest authentication (RFC 2617 challenge-response flow)
    async fn send_with_digest_auth(
        &self,
        request_data: RequestData,
        start_time: std::time::Instant,
        variable_store: VariableStore,
    ) -> std::result::Result<(ResponseData, VariableStore), HttpError> {
        let (username, password) = match &request_data.auth {
            AuthType::Digest(d) => (d.username.clone(), d.password.clone()),
            _ => unreachable!("send_with_digest_auth called with non-digest auth"),
        };

        // Send initial request without auth to get the challenge
        let (request_builder, initial_headers) = self.build_request_builder(&request_data, None);
        let response = self.execute_request(request_builder).await?;

        // Check for 401 with Digest challenge
        // A server may offer several schemes, one header each, in any case.
        let digest_challenge = response
            .headers()
            .get_all("www-authenticate")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| {
                value
                    .get(..6)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("digest"))
            })
            // digest_auth only reads the scheme spelled `Digest`.
            .map(|value| format!("Digest{}", &value[6..]));
        if response.status() == 401
            && let Some(www_auth_str) = digest_challenge
        {
            let www_auth_str = www_auth_str.as_str();
            tracing::info!("Received Digest challenge, computing auth response");

            // Parse the challenge and compute the digest response
            let mut prompt = match digest_auth::parse(www_auth_str) {
                Ok(p) => p,
                Err(e) => {
                    return Err(HttpError::new(
                        "Failed to parse Digest challenge",
                        format!("Failed to parse WWW-Authenticate header: {}", e),
                    ));
                }
            };

            // The digest covers the request target as sent: path and query.
            let uri = digest_uri(&crate::domain::join_query(
                &request_data.url,
                &request_data.query_params,
            ));

            let context = digest_auth::AuthContext::new(&username, &password, &uri);

            let auth_header = match prompt.respond(&context) {
                Ok(header) => header.to_string(),
                Err(e) => {
                    return Err(HttpError::new(
                        "Failed to compute Digest response",
                        format!("Failed to compute digest auth response: {}", e),
                    ));
                }
            };

            tracing::info!("Retrying request with Digest authentication");

            // Retry with the computed auth header
            let (request_builder, mut request_headers) =
                self.build_request_builder(&request_data, Some(auth_header.clone()));
            request_headers.push(KeyValuePair {
                key: "Authorization".to_string(),
                value: auth_header,
                enabled: true,
            });

            let response = self.execute_request(request_builder).await?;

            return self
                .process_response(
                    response,
                    request_data,
                    request_headers,
                    start_time,
                    variable_store,
                )
                .await;
        }

        // Return initial response (either success or non-digest 401)
        self.process_response(
            response,
            request_data,
            initial_headers,
            start_time,
            variable_store,
        )
        .await
    }

    /// Build a request builder with optional extra auth header (for digest retry)
    fn build_request_builder(
        &self,
        request_data: &RequestData,
        extra_auth_header: Option<String>,
    ) -> (reqwest::RequestBuilder, Vec<KeyValuePair>) {
        let url = crate::domain::join_query(&request_data.url, &request_data.query_params);
        let options = request_data.http_file.as_ref();
        let client = if options.is_some_and(|o| o.no_redirect) {
            &self.no_redirect_client
        } else {
            &self.client
        };
        let mut request = client.request(map_http_method(request_data.method), &url);
        if let Some(timeout) = options.and_then(|o| o.timeout) {
            request = request.timeout(timeout);
        }

        let mut request_headers: Vec<KeyValuePair> = Vec::new();

        // A form with file fields goes out as multipart, which sets its own
        // Content-Type with the boundary.
        let multipart_form = is_urlencoded_form(request_data) && has_file_fields(request_data);

        // Add headers
        for header in &request_data.headers {
            if header.enabled
                && !(multipart_form && header.key.eq_ignore_ascii_case("content-type"))
            {
                request = request.header(&header.key, &header.value);
                request_headers.push(header.clone());
            }
        }

        // Ask for the encodings we decode, unless the request picks its own.
        if !request_headers
            .iter()
            .any(|header| header.key.eq_ignore_ascii_case("accept-encoding"))
        {
            request = request.header("Accept-Encoding", encoding::ACCEPT_ENCODING);
            request_headers.push(KeyValuePair {
                key: "Accept-Encoding".to_string(),
                value: encoding::ACCEPT_ENCODING.to_string(),
                enabled: true,
            });
        }

        // Add extra auth header if provided (for digest retry)
        if let Some(auth_header) = extra_auth_header {
            request = request.header("Authorization", &auth_header);
        } else {
            // Apply standard auth
            let (req, auth_headers) = self.apply_auth_with_tracking(request, &request_data.auth);
            request = req;
            request_headers.extend(auth_headers);
        }

        if request_data.sends_body() {
            request = self.add_request_body(request, request_data);
        }

        (request, request_headers)
    }

    /// Add body to request, handling form data and file uploads
    fn add_request_body(
        &self,
        mut request: reqwest::RequestBuilder,
        request_data: &RequestData,
    ) -> reqwest::RequestBuilder {
        // .http bodies are sent as written, with `< file` lines replaced by
        // the files' bytes.
        if let Some(options) = &request_data.http_file {
            let multipart = request_data.headers.iter().any(|h| {
                h.enabled
                    && h.key.eq_ignore_ascii_case("content-type")
                    && h.value.to_ascii_lowercase().starts_with("multipart/")
            });
            return request.body(body_files::body_bytes(
                &request_data.body,
                &options.dir,
                multipart,
            ));
        }

        // A form with file fields goes out as multipart.
        if is_urlencoded_form(request_data) {
            if has_file_fields(request_data) {
                let mut form = reqwest::multipart::Form::new();

                for pair in request_data.body.split('&') {
                    if let Some((raw_key, raw_value)) = pair.split_once('=') {
                        let key = form_decode(raw_key);
                        // File paths are written as they are, not encoded.
                        let value = if raw_value.starts_with('@') {
                            raw_value.to_string()
                        } else {
                            form_decode(raw_value)
                        };

                        if let Some(value_str) = value.strip_prefix('@') {
                            match std::fs::read(value_str) {
                                Ok(file_contents) => {
                                    let file_name = std::path::Path::new(value_str)
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("file");
                                    let part = reqwest::multipart::Part::bytes(file_contents)
                                        .file_name(file_name.to_string());
                                    form = form.part(key.to_string(), part);
                                }
                                Err(e) => {
                                    tracing::error!("Failed to read file '{}': {}", value_str, e);
                                    form = form.text(key.to_string(), value.to_string());
                                }
                            }
                        } else {
                            form = form.text(key.to_string(), value.to_string());
                        }
                    }
                }

                request = request.multipart(form);
            } else {
                request = request.body(request_data.body.clone());
            }
        } else {
            request = request.body(request_data.body.clone());
        }

        request
    }

    /// Execute a request and return the response
    async fn execute_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> std::result::Result<reqwest::Response, HttpError> {
        async_compat::Compat::new(request.send())
            .await
            .map_err(|e| HttpError::from_reqwest_error(&e))
    }

    /// Process response into ResponseData and execute post-response scripts
    async fn process_response(
        &self,
        response: reqwest::Response,
        request_data: RequestData,
        request_headers: Vec<KeyValuePair>,
        start_time: std::time::Instant,
        variable_store: VariableStore,
    ) -> std::result::Result<(ResponseData, VariableStore), HttpError> {
        let status = response.status();
        let status_code = status.as_u16();
        let status_text = status.canonical_reason().map(|s| s.to_string());

        // Get response headers
        let response_headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value.to_str().ok().map(|v| KeyValuePair {
                    key: name.to_string(),
                    value: v.to_string(),
                    enabled: true,
                })
            })
            .collect::<Vec<_>>();

        let header_value = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        // Detect response format to determine how to read the body
        let content_type = header_value("content-type");
        let content_encoding = header_value("content-encoding");
        let response_format = ResponseFormat::from_content_type(&content_type);
        let is_binary_response = matches!(
            response_format,
            ResponseFormat::Image(_) | ResponseFormat::Pdf | ResponseFormat::Binary
        );

        // The body arrives as sent, compressed or not.
        let raw_body = async_compat::Compat::new(response.bytes())
            .await
            .map_err(|e| {
                HttpError::new(
                    "Failed to read response body",
                    format!("Failed to read response body: {}", e),
                )
            })?;

        let (decoded_body, encoded) = if encoding::is_encoded(&content_encoding) {
            let decoded = encoding::decode(&raw_body, &content_encoding).map_err(|e| {
                HttpError::new(
                    "Failed to decode response body",
                    format!("Failed to decode response body: {}", e),
                )
            })?;
            let encoded = EncodedBody {
                encoding: content_encoding.clone(),
                size: raw_body.len(),
            };
            (decoded, Some(encoded))
        } else {
            (raw_body.to_vec(), None)
        };

        let latency = start_time.elapsed();
        let response_size = decoded_body.len();

        // Keep bytes for binary responses, text for everything else
        let (response_body, body_bytes) = if is_binary_response {
            let placeholder = format!("[Binary data: {} bytes]", response_size);
            (placeholder, Some(decoded_body))
        } else {
            (encoding::decode_text(&decoded_body, &content_type), None)
        };

        let response_data = ResponseData {
            status_code: Some(status_code),
            status_text: status_text.clone(),
            latency: Some(latency),
            size: Some(response_size),
            headers: response_headers,
            request_headers,
            body: response_body,
            body_bytes,
            url: Some(request_data.url.clone()),
            encoded,
            request_body: request_data.body.clone(),
        };

        // Execute post-response script if present
        if let Some(post_response_script) = &request_data.post_response_script {
            tracing::info!("Executing post-response script");
            if let Err(e) = self.script_execution_service.execute_post_response_script(
                post_response_script,
                &request_data,
                &response_data,
                &variable_store,
            ) {
                tracing::error!("Failed to execute post-response script: {}", e);
                return Err(HttpError::new(
                    "Post-response script execution failed",
                    format!("Post-response script execution failed: {}", e),
                ));
            }
        }

        tracing::info!(
            "Request completed: {} {} ({} bytes, {}ms)",
            status_code,
            status_text.unwrap_or_else(|| "Unknown".to_string()),
            response_size,
            latency.as_millis()
        );

        // Check for dirty environment variables
        let dirty_vars = variable_store.get_dirty_env_vars();
        if !dirty_vars.is_empty() {
            tracing::info!(
                "Environment variables modified by scripts: {:?}",
                dirty_vars.keys().collect::<Vec<_>>()
            );
        }

        Ok((response_data, variable_store))
    }

    /// Apply authentication to a request builder and track the headers added
    fn apply_auth_with_tracking(
        &self,
        request: reqwest::RequestBuilder,
        auth: &AuthType,
    ) -> (reqwest::RequestBuilder, Vec<KeyValuePair>) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let mut headers = Vec::new();
        let request = match auth {
            AuthType::None
            | AuthType::Inherit
            | AuthType::Digest(_)
            | AuthType::Unsupported { .. } => request,
            AuthType::Basic(basic) => {
                let encoded = STANDARD.encode(format!("{}:{}", basic.username, basic.password));
                headers.push(KeyValuePair {
                    key: "Authorization".to_string(),
                    value: format!("Basic {}", encoded),
                    enabled: true,
                });
                request.header("Authorization", format!("Basic {}", encoded))
            }
            AuthType::Key(key) => {
                headers.push(KeyValuePair {
                    key: key.header.clone(),
                    value: key.value.clone(),
                    enabled: true,
                });
                request.header(&key.header, &key.value)
            }
            AuthType::OAuth2(oauth) => {
                let mut request = request;
                for (name, value) in oauth2_headers(oauth) {
                    request = request.header(&name, &value);
                    headers.push(KeyValuePair {
                        key: name,
                        value,
                        enabled: true,
                    });
                }
                request
            }
            AuthType::Jwt(jwt) => {
                if let Some(token) = &jwt.access_token {
                    let token_type = jwt.token_type.as_deref().unwrap_or("Bearer");
                    let header_value = format!("{} {}", token_type, token);
                    headers.push(KeyValuePair {
                        key: "Authorization".to_string(),
                        value: header_value.clone(),
                        enabled: true,
                    });
                    request.header("Authorization", &header_value)
                } else {
                    request
                }
            }
        };

        (request, headers)
    }
}

/// The headers that carry an OAuth2 token, as the settings place it.
fn oauth2_headers(oauth: &OAuth2Auth) -> Vec<(String, String)> {
    let name = match oauth.header_name.trim() {
        "" => "Authorization".to_string(),
        name => name.to_string(),
    };
    let prefixed = |token: &str| match oauth.header_prefix.trim() {
        "" => token.to_string(),
        prefix => format!("{prefix} {token}"),
    };
    let access = oauth.access_token.as_deref().filter(|t| !t.is_empty());
    let id = oauth.id_token.as_deref().filter(|t| !t.is_empty());

    let mut headers = Vec::new();
    match oauth.token_to_send {
        OAuth2TokenKind::Access => headers.extend(access.map(|t| (name, prefixed(t)))),
        OAuth2TokenKind::Id => {
            if id.is_none() && access.is_some() {
                tracing::warn!("The OAuth2 token response had no id_token to send");
            }
            headers.extend(id.map(|t| (name, prefixed(t))));
        }
        OAuth2TokenKind::Both => {
            headers.extend(access.map(|t| (name, prefixed(t))));
            let id_header = match oauth.id_token_header.trim() {
                "" => "X-ID-Token",
                header => header,
            };
            headers.extend(id.map(|t| (id_header.to_string(), t.to_string())));
        }
    }
    headers
}

/// The request target of `url` for a Digest response: its path and query
/// as reqwest sends them, percent encoded and without the fragment.
fn digest_uri(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(url) => match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        },
        Err(_) => {
            let url = url.split('#').next().unwrap_or(url);
            url.find("://")
                .map(|scheme_end| &url[scheme_end + 3..])
                .and_then(|rest| rest.find(['/', '?']).map(|start| &rest[start..]))
                .map(|target| {
                    if target.starts_with('?') {
                        format!("/{target}")
                    } else {
                        target.to_string()
                    }
                })
                .unwrap_or_else(|| "/".to_string())
        }
    }
}

/// Whether the request is an urlencoded form from the editor, by its enabled
/// Content-Type, parameters such as `; charset=UTF-8` aside. A .http request
/// sends its body as written.
fn is_urlencoded_form(request_data: &RequestData) -> bool {
    request_data.http_file.is_none()
        && request_data.headers.iter().any(|h| {
            h.enabled
                && h.key.eq_ignore_ascii_case("content-type")
                && crate::domain::mime_type(&h.value) == "application/x-www-form-urlencoded"
        })
}

/// Decode a urlencoded form key or value, with `+` as a space. Text that is
/// not valid percent encoding stays as written rather than being dropped.
fn form_decode(text: &str) -> String {
    let spaced = text.replace('+', " ");
    urlencoding::decode(&spaced)
        .map(|decoded| decoded.into_owned())
        .unwrap_or(spaced)
}

/// Whether a urlencoded body has file fields (`name=@path`), which are sent
/// as multipart. An `@` elsewhere, as in `email=a@b.com`, is plain data.
fn has_file_fields(request_data: &RequestData) -> bool {
    request_data.body.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(_, value)| value.starts_with('@'))
    })
}

/// Write a response body to `path`. Without `overwrite`, an existing file is
/// kept and the body goes to `name-1.ext`, `name-2.ext` and so on.
fn save_response_file(response: &ResponseData, path: &std::path::Path, overwrite: bool) {
    let target = if overwrite || !path.exists() {
        path.to_path_buf()
    } else {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let extension = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        (1..)
            .map(|n| path.with_file_name(format!("{stem}-{n}{extension}")))
            .find(|candidate| !candidate.exists())
            .unwrap_or_else(|| path.to_path_buf())
    };
    let bytes = response
        .body_bytes
        .as_deref()
        .unwrap_or(response.body.as_bytes());
    let result = target
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&target, bytes));
    match result {
        Ok(()) => tracing::info!("Saved the response to {}", target.display()),
        Err(error) => {
            tracing::error!(
                "Could not save the response to {}: {}",
                target.display(),
                error
            )
        }
    }
}

fn map_http_method(method: HttpMethod) -> reqwest::Method {
    match method {
        HttpMethod::Get => reqwest::Method::GET,
        HttpMethod::Post => reqwest::Method::POST,
        HttpMethod::Put => reqwest::Method::PUT,
        HttpMethod::Delete => reqwest::Method::DELETE,
        HttpMethod::Patch => reqwest::Method::PATCH,
        HttpMethod::Head => reqwest::Method::HEAD,
        HttpMethod::Options => reqwest::Method::OPTIONS,
    }
}

/// Content type detection for response formatting
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseFormat {
    Json,
    Xml,
    Html,
    PlainText,
    Binary,
    Image(gpui::ImageFormat),
    Pdf,
    Unknown,
}

fn image_format_from_content_type(content_type: &str) -> Option<gpui::ImageFormat> {
    let ct = content_type.to_lowercase();
    if ct.contains("image/png") {
        Some(gpui::ImageFormat::Png)
    } else if ct.contains("image/jpeg") || ct.contains("image/jpg") {
        Some(gpui::ImageFormat::Jpeg)
    } else if ct.contains("image/webp") {
        Some(gpui::ImageFormat::Webp)
    } else if ct.contains("image/gif") {
        Some(gpui::ImageFormat::Gif)
    } else if ct.contains("image/svg+xml") {
        Some(gpui::ImageFormat::Svg)
    } else if ct.contains("image/bmp") {
        Some(gpui::ImageFormat::Bmp)
    } else if ct.contains("image/tiff") {
        Some(gpui::ImageFormat::Tiff)
    } else if ct.contains("image/x-icon") || ct.contains("image/vnd.microsoft.icon") {
        Some(gpui::ImageFormat::Ico)
    } else {
        None
    }
}

impl ResponseFormat {
    pub fn from_content_type(content_type: &str) -> Self {
        let content_type = content_type.to_lowercase();

        if content_type.contains("json") {
            ResponseFormat::Json
        } else if content_type.contains("xml") && !content_type.contains("image/svg+xml") {
            ResponseFormat::Xml
        } else if content_type.contains("html") {
            ResponseFormat::Html
        } else if content_type.contains("text") || content_type.contains("plain") {
            ResponseFormat::PlainText
        } else if content_type.contains("application/pdf") {
            ResponseFormat::Pdf
        } else if let Some(img_format) = image_format_from_content_type(&content_type) {
            ResponseFormat::Image(img_format)
        } else if content_type.contains("application/octet-stream")
            || content_type.contains("image/")
            || content_type.contains("video/")
            || content_type.contains("audio/")
        {
            ResponseFormat::Binary
        } else {
            ResponseFormat::Unknown
        }
    }

    pub fn detect_from_content(content: &str, headers: &[KeyValuePair]) -> Self {
        // Try to detect from content-type header first
        if let Some(content_type_header) = headers
            .iter()
            .find(|h| h.key.to_lowercase() == "content-type")
        {
            return Self::from_content_type(&content_type_header.value);
        }

        // Try to detect from content
        let content_trimmed = content.trim();

        // Check if it looks like JSON
        if (content_trimmed.starts_with('{') && content_trimmed.ends_with('}'))
            || (content_trimmed.starts_with('[') && content_trimmed.ends_with(']'))
        {
            return ResponseFormat::Json;
        }

        // Check if it looks like XML
        if content_trimmed.starts_with('<') && content_trimmed.ends_with('>') {
            return ResponseFormat::Xml;
        }

        // Check if it looks like HTML
        if content_trimmed.to_lowercase().starts_with("<html")
            || content_trimmed.to_lowercase().starts_with("<!doctype html")
        {
            return ResponseFormat::Html;
        }

        ResponseFormat::Unknown
    }

    pub fn language_string(&self) -> &'static str {
        match self {
            ResponseFormat::Json => "json",
            ResponseFormat::Xml => "xml",
            ResponseFormat::Html => "html",
            ResponseFormat::PlainText => "text",
            ResponseFormat::Binary => "text",
            ResponseFormat::Image(_) => "text",
            ResponseFormat::Pdf => "text",
            ResponseFormat::Unknown => "text",
        }
    }

    /// Format content with pretty printing if it's JSON
    pub fn format_content(&self, content: &str) -> String {
        match self {
            ResponseFormat::Json => match serde_json::from_str::<serde_json::Value>(content) {
                Ok(value) => {
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| content.to_string())
                }
                Err(_) => content.to_string(),
            },
            ResponseFormat::Xml => format_xml(content).unwrap_or_else(|| content.to_string()),
            _ => content.to_string(),
        }
    }
}

/// The XML indented by two spaces, or `None` when it is not well formed.
pub(crate) fn format_xml(content: &str) -> Option<String> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;
    use quick_xml::writer::Writer;
    use std::io::Cursor;

    let mut reader = Reader::from_str(content);
    reader.config_mut().trim_text(true);

    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);

    loop {
        match reader.read_event().ok()? {
            Event::Eof => break,
            e => writer.write_event(e).ok()?,
        }
    }

    String::from_utf8(writer.into_inner().into_inner()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_toasts_come_with_a_failed_request() {
        let client = HttpClientService::new(5).unwrap();
        let request = RequestData {
            url: "http://localhost:1/never-sent".into(),
            pre_request_script: Some(
                "bro.notify('Signing failed', 'error'); throw new Error('no key');".into(),
            ),
            ..Default::default()
        };
        let error = smol::block_on(client.send_request(request, None, None, None, None))
            .expect_err("the script throws");
        assert_eq!(error.notifications.len(), 1);
        assert_eq!(error.notifications[0].message, "Signing failed");
        assert_eq!(
            error.notifications[0].level,
            crate::scripting::NotifyLevel::Error
        );
    }

    #[test]
    fn digest_uri_is_the_request_target() {
        assert_eq!(digest_uri("https://h/a/b?x=1#frag"), "/a/b?x=1");
        assert_eq!(digest_uri("https://h?x=1"), "/?x=1");
        assert_eq!(digest_uri("https://h"), "/");
        assert_eq!(
            digest_uri("https://h/café/a b?q=x y&s='1'"),
            "/caf%C3%A9/a%20b?q=x%20y&s=%271%27"
        );
    }

    #[test]
    fn test_content_type_detection() {
        assert_eq!(
            ResponseFormat::from_content_type("application/json"),
            ResponseFormat::Json
        );
        assert_eq!(
            ResponseFormat::from_content_type("text/html"),
            ResponseFormat::Html
        );
        assert_eq!(
            ResponseFormat::from_content_type("application/xml"),
            ResponseFormat::Xml
        );
        assert_eq!(
            ResponseFormat::from_content_type("text/plain"),
            ResponseFormat::PlainText
        );
        assert_eq!(
            ResponseFormat::from_content_type("application/octet-stream"),
            ResponseFormat::Binary
        );
    }

    #[test]
    fn test_image_content_type_detection() {
        assert_eq!(
            ResponseFormat::from_content_type("image/png"),
            ResponseFormat::Image(gpui::ImageFormat::Png)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/jpeg"),
            ResponseFormat::Image(gpui::ImageFormat::Jpeg)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/webp"),
            ResponseFormat::Image(gpui::ImageFormat::Webp)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/gif"),
            ResponseFormat::Image(gpui::ImageFormat::Gif)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/svg+xml"),
            ResponseFormat::Image(gpui::ImageFormat::Svg)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/bmp"),
            ResponseFormat::Image(gpui::ImageFormat::Bmp)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/tiff"),
            ResponseFormat::Image(gpui::ImageFormat::Tiff)
        );
        assert_eq!(
            ResponseFormat::from_content_type("image/x-icon"),
            ResponseFormat::Image(gpui::ImageFormat::Ico)
        );
        // Unsupported image format should fall through to Binary
        assert_eq!(
            ResponseFormat::from_content_type("image/avif"),
            ResponseFormat::Binary
        );
    }

    #[test]
    fn test_pdf_content_type_detection() {
        assert_eq!(
            ResponseFormat::from_content_type("application/pdf"),
            ResponseFormat::Pdf
        );
        assert_eq!(
            ResponseFormat::from_content_type("application/pdf; charset=utf-8"),
            ResponseFormat::Pdf
        );
    }

    #[test]
    fn test_content_detection() {
        let json_content = r#"{"key": "value"}"#;
        let headers = vec![KeyValuePair {
            key: "content-type".to_string(),
            value: "application/json".to_string(),
            enabled: true,
        }];

        assert_eq!(
            ResponseFormat::detect_from_content(json_content, &headers),
            ResponseFormat::Json
        );
    }

    #[test]
    fn test_json_formatting() {
        let format = ResponseFormat::Json;

        // Test with valid JSON
        let compact_json = r#"{"name":"John","age":30,"city":"New York"}"#;
        let expected_pretty = r#"{
  "name": "John",
  "age": 30,
  "city": "New York"
}"#;
        assert_eq!(format.format_content(compact_json), expected_pretty);

        // Test with invalid JSON - should return original
        let invalid_json = r#"{"name":"John","age":30,"city":"New York""#;
        assert_eq!(format.format_content(invalid_json), invalid_json);
    }

    #[test]
    fn test_non_json_formatting() {
        let format = ResponseFormat::PlainText;
        let text_content = "Just some plain text";
        assert_eq!(format.format_content(text_content), text_content);

        let format = ResponseFormat::Xml;
        let xml_content = "<root><item>value</item></root>";
        assert_eq!(
            format.format_content(xml_content),
            "<root>\n  <item>value</item>\n</root>"
        );
    }
}
