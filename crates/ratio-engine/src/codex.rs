use std::{
    env,
    fs::File,
    io::Read,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, RequestBuilder, StatusCode, Url, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::Mutex,
    time::timeout,
};

pub(crate) const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const ACCOUNTS_URL: &str = "https://chatgpt.com/backend-api/wham/accounts/check";
const MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const ACCOUNT_HEADER: &str = "chatgpt-account-id";
const ROUTING_HEADER: &str = "x-openai-account-routing-override";
const ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub(crate) const DAYBREAK_BLUE: &str = "daybreak_blue";
const ORIGINATOR: &str = "codex_cli_rs";
const NO_CONSTRAINT: &str = "NO_CONSTRAINT";
const DEFAULT_MODEL: &str = "gpt-6.2-sol";
const DEFAULT_WINDOW: usize = 500_000;
const DEFAULT_EFFORT: &str = "low";

fn codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".codex")))
}

#[derive(Default, Deserialize)]
pub(crate) struct Catalog {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    slug: String,
    visibility: Option<String>,
    context_window: Option<usize>,
    default_reasoning_level: Option<String>,
    service_tiers: Option<Vec<ServiceTier>>,
    available_access_programs: Option<AccessPrograms>,
}

#[derive(Deserialize)]
struct ServiceTier {
    id: String,
}

#[derive(Deserialize)]
struct AccessPrograms {
    cyber: Option<Vec<String>>,
}

impl Catalog {
    pub(crate) fn load() -> Self {
        codex_home()
            .and_then(|home| File::open(home.join("models_cache.json")).ok())
            .and_then(|file| serde_json::from_reader(file.take(8 * 1024 * 1024)).ok())
            .unwrap_or_default()
    }

    pub(crate) fn default_model(&self) -> &str {
        self.models
            .iter()
            .find(|model| {
                !model.slug.trim().is_empty()
                    && matches!(model.visibility.as_deref(), None | Some("list"))
                    && model.context_window.is_some_and(|window| window >= 2)
            })
            .map_or(DEFAULT_MODEL, |model| &model.slug)
    }

    pub(crate) fn context_window(&self, slug: &str) -> Option<usize> {
        self.models
            .iter()
            .find(|model| model.slug == slug)
            .and_then(|model| model.context_window)
            .filter(|&window| window >= 2)
            .or((slug == DEFAULT_MODEL).then_some(DEFAULT_WINDOW))
    }

    pub(crate) fn reasoning_effort(&self, slug: &str) -> Option<&str> {
        self.models
            .iter()
            .find(|model| model.slug == slug)
            .and_then(|model| model.default_reasoning_level.as_deref())
            .or((slug == DEFAULT_MODEL).then_some(DEFAULT_EFFORT))
    }

    async fn discover(client: &Client, credentials: &Credentials) -> Result<Option<Self>> {
        let version = credentials
            .client_version
            .as_deref()
            .context("Codex did not report a client version for model discovery")?;
        let mut url = Url::parse(MODELS_URL)?;
        url.query_pairs_mut().append_pair("client_version", version);
        let request = credentials
            .authorize(client.get(url))
            .header("version", version)
            .header(header::ACCEPT, "application/json");
        read_metadata(request, 8 * 1024 * 1024, "Codex model catalog").await
    }

    fn check_options(&self, slug: &str, daybreak: bool, tier: Option<&str>) -> Result<()> {
        let model = self
            .models
            .iter()
            .find(|model| model.slug == slug)
            .with_context(|| {
                format!("model {slug} is missing from this account's Codex catalog")
            })?;
        if daybreak {
            let programs = model
                .available_access_programs
                .as_ref()
                .and_then(|programs| programs.cyber.as_deref())
                .unwrap_or_default();
            ensure!(
                programs.iter().any(|program| program == DAYBREAK_BLUE),
                "Daybreak Blue is unavailable for {slug} on this ChatGPT account"
            );
        }
        if let Some(tier) = tier.filter(|tier| *tier != "flex") {
            let tiers = model.service_tiers.as_deref().unwrap_or_default();
            ensure!(
                tiers.iter().any(|entry| entry.id == tier),
                "Codex service tier {tier} is unavailable for {slug} on this ChatGPT account"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Claims {
    exp: u64,
    sub: String,
    #[serde(rename = "https://api.openai.com/auth")]
    account: AccountClaims,
}

#[derive(Deserialize)]
struct AccountClaims {
    chatgpt_account_id: String,
}

struct Credentials {
    bearer: header::HeaderValue,
    account: header::HeaderValue,
    claims: Claims,
    client_version: Option<String>,
}

impl Credentials {
    fn new(token: &str, client_version: Option<String>) -> Result<Self> {
        // These claims select the workspace and trigger refresh. ChatGPT
        // verifies the token itself when resolving the workspace and on every turn.
        let claims: Claims = token
            .split('.')
            .nth(1)
            .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
            .and_then(|payload| serde_json::from_slice(&payload).ok())
            .context("Codex returned a ChatGPT token without account or expiry claims")?;
        ensure!(
            !claims.sub.is_empty() && !claims.account.chatgpt_account_id.is_empty(),
            "Codex returned a ChatGPT token without an account or user"
        );
        let mut bearer = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .context("invalid Codex authorization header")?;
        bearer.set_sensitive(true);
        let mut account = header::HeaderValue::from_str(&claims.account.chatgpt_account_id)
            .context("invalid ChatGPT account header")?;
        account.set_sensitive(true);
        Ok(Self {
            bearer,
            account,
            claims,
            client_version,
        })
    }

    fn expiring(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        self.claims.exp <= now.as_secs().saturating_add(5 * 60)
    }

    fn verify_identity(&self, previous: &Self) -> Result<()> {
        ensure!(
            self.claims.sub == previous.claims.sub && self.account == previous.account,
            "the Codex sign-in changed during authentication. Restart the Ratio run."
        );
        Ok(())
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .header(header::AUTHORIZATION, self.bearer.clone())
            .header(ACCOUNT_HEADER, self.account.clone())
            .header(
                header::USER_AGENT,
                concat!("Ratio/", env!("CARGO_PKG_VERSION")),
            )
            .header("originator", ORIGINATOR)
    }
}

#[derive(Deserialize)]
struct Accounts {
    accounts: Vec<Workspace>,
}

#[derive(Deserialize)]
struct Workspace {
    id: String,
    workspace_backend_origin: Option<String>,
    account_routing_override: Option<String>,
}

struct Route {
    endpoint: Url,
    routing_override: Option<header::HeaderValue>,
}

impl Route {
    fn from_accounts(accounts: Accounts, account_id: &str) -> Result<Self> {
        let mut matches = accounts
            .accounts
            .into_iter()
            .filter(|entry| entry.id == account_id);
        let workspace = matches
            .next()
            .context("signed-in workspace missing from ChatGPT routing")?;
        ensure!(
            matches.next().is_none(),
            "duplicate workspace in ChatGPT routing"
        );
        let mut endpoint = match workspace.workspace_backend_origin.as_deref() {
            Some(NO_CONSTRAINT) => Url::parse("https://chatgpt.com")?,
            Some(origin) => {
                let url = Url::parse(origin).ok().filter(|url| {
                    origin.trim() == origin
                        && url.scheme() == "https"
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.path() == "/"
                        && url.query().is_none()
                        && url.fragment().is_none()
                });
                url.context("invalid ChatGPT workspace backend origin")?
            }
            None => anyhow::bail!("missing ChatGPT workspace backend origin"),
        };
        endpoint.set_path("/backend-api/codex/responses");
        let routing_override = match workspace.account_routing_override.as_deref() {
            Some(NO_CONSTRAINT) => None,
            Some("us") => Some(header::HeaderValue::from_static("us")),
            Some("us_cr") => Some(header::HeaderValue::from_static("us_cr")),
            _ => anyhow::bail!("invalid ChatGPT account routing override"),
        };
        Ok(Self {
            endpoint,
            routing_override,
        })
    }

    async fn discover(client: &Client, credentials: &Credentials) -> Result<Option<Self>> {
        let request = credentials.authorize(client.get(ACCOUNTS_URL));
        let accounts = read_metadata(request, 1024 * 1024, "ChatGPT workspace routing").await?;
        accounts
            .map(|accounts| {
                Self::from_accounts(accounts, &credentials.claims.account.chatgpt_account_id)
            })
            .transpose()
    }
}

// Do not include an authenticated metadata response body in diagnostics.
async fn read_metadata<T: DeserializeOwned>(
    request: RequestBuilder,
    limit: usize,
    description: &str,
) -> Result<Option<T>> {
    let mut response = request
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("fetch {description}"))?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    response
        .error_for_status_ref()
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("fetch {description}"))?;
    ensure!(
        status.is_success(),
        "{description} returned HTTP {}",
        status.as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            bytes.len() + chunk.len() <= limit,
            "{description} response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<T>(&bytes)
        .ok()
        .map(Some)
        .with_context(|| format!("invalid {description} response"))
}

pub(crate) struct Session {
    credentials: Credentials,
    route: Route,
    models: Option<Catalog>,
}

impl Session {
    async fn discover(
        client: &Client,
        credentials: &Credentials,
        discover_models: bool,
    ) -> Result<Option<(Route, Option<Catalog>)>> {
        let Some(route) = Route::discover(client, credentials).await? else {
            return Ok(None);
        };
        let models = if discover_models {
            let Some(models) = Catalog::discover(client, credentials).await? else {
                return Ok(None);
            };
            Some(models)
        } else {
            None
        };
        Ok(Some((route, models)))
    }

    pub(crate) fn request(
        &self,
        client: &Client,
        model: &str,
        daybreak: bool,
        tier: Option<&str>,
    ) -> Result<RequestBuilder> {
        if daybreak || tier.is_some_and(|tier| tier != "flex") {
            self.models
                .as_ref()
                .context("missing live Codex model catalog")?
                .check_options(model, daybreak, tier)?;
        }
        let mut request = self
            .credentials
            .authorize(client.post(self.route.endpoint.clone()));
        if let Some(value) = &self.route.routing_override {
            request = request.header(ROUTING_HEADER, value.clone());
        }
        if let Some(hint) = routing_hint(model, tier) {
            request = request.header(ROUTING_HINT_HEADER, hint);
        }
        Ok(request)
    }
}

fn routing_hint(model: &str, tier: Option<&str>) -> Option<String> {
    if model.is_empty()
        || !model
            .bytes()
            .all(|byte| (0x21..0x7f).contains(&byte) && !b";=".contains(&byte))
    {
        return None;
    }
    Some(match tier {
        Some(tier) => format!("model={model};tier={tier}"),
        None => format!("model={model}"),
    })
}

pub(crate) struct Auth {
    current: Mutex<Option<Arc<Session>>>,
    secrets: RwLock<Vec<String>>,
    discover_models: bool,
}

impl Auth {
    pub(crate) fn new(discover_models: bool) -> Self {
        Self {
            current: Mutex::default(),
            secrets: RwLock::default(),
            discover_models,
        }
    }

    pub(crate) async fn session(
        &self,
        client: &Client,
        rejected: Option<&Session>,
    ) -> Result<Arc<Session>> {
        let mut current = self.current.lock().await;
        if let Some(session) = current.as_ref() {
            let rejected_current =
                rejected.is_some_and(|rejected| std::ptr::eq(rejected, &**session));
            if !rejected_current && !session.credentials.expiring() {
                return Ok(Arc::clone(session));
            }
        }

        let mut credentials = self.load(current.is_some()).await?;
        if let Some(session) = current.as_ref() {
            credentials.verify_identity(&session.credentials)?;
        }
        let mut metadata = Session::discover(client, &credentials, self.discover_models).await?;
        if metadata.is_none() && current.is_none() {
            let refreshed = self.load(true).await?;
            refreshed.verify_identity(&credentials)?;
            credentials = refreshed;
            metadata = Session::discover(client, &credentials, self.discover_models).await?;
        }
        let (route, models) = metadata
            .context("ChatGPT rejected the Codex sign-in. Run `codex login` and try again.")?;
        let session = Arc::new(Session {
            credentials,
            route,
            models,
        });
        *current = Some(Arc::clone(&session));
        Ok(session)
    }

    async fn load(&self, refresh: bool) -> Result<Credentials> {
        let (token, version) = timeout(Duration::from_secs(45), cli_token(refresh))
            .await
            .context("timed out reading the Codex sign-in")??;
        let credentials = Credentials::new(&token, version)?;
        let mut secrets = self.secrets.write().expect("Codex secrets lock");
        if !secrets.contains(&token) {
            secrets.push(token);
        }
        Ok(credentials)
    }

    pub(crate) fn redact(&self, mut text: String) -> String {
        for secret in self.secrets.read().expect("Codex secrets lock").iter() {
            text = text.replace(secret, "[redacted]");
        }
        text
    }
}

async fn cli_token(refresh: bool) -> Result<(String, Option<String>)> {
    // Let Codex read and refresh whichever credential store its user configured.
    // Start outside the target worktree so its project config cannot select auth.
    let home = env::home_dir().context("could not find the user home for Codex")?;
    let codex_home = codex_home()
        .map(|path| env::current_dir().map(|cwd| cwd.join(path)))
        .transpose()?;
    let spawn = |program| {
        let mut command = Command::new(program);
        command
            .args(["-c", "model_provider='openai'", "app-server"])
            .current_dir(&home)
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(path) = &codex_home {
            command.env("CODEX_HOME", path);
        }
        command.spawn()
    };
    let child = spawn("codex");
    #[cfg(windows)]
    let child = match child {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => spawn("codex.cmd"),
        result => result,
    };
    let mut child = child.context("start Codex CLI. Install Codex and run `codex login`")?;
    let mut input = child.stdin.take().context("open Codex input")?;
    let output = child.stdout.take().context("open Codex output")?;
    let mut output = BufReader::new(output.take(1024 * 1024));
    let hello = json!({"id":1,"method":"initialize","params":{"clientInfo":{
        "name":"ratio","version":env!("CARGO_PKG_VERSION")
    }}});
    input.write_all(format!("{hello}\n").as_bytes()).await?;
    let initialized = rpc_result(&mut output, 1).await?;
    let version = initialized["userAgent"]
        .as_str()
        .and_then(client_version)
        .map(str::to_owned);
    let auth = json!({"id":2,"method":"getAuthStatus","params":{"includeToken":true,"refreshToken":refresh}});
    input
        .write_all(format!("{{\"method\":\"initialized\"}}\n{auth}\n").as_bytes())
        .await?;
    let result = rpc_result(&mut output, 2).await?;
    ensure!(
        result["authMethod"] == "chatgpt",
        "Codex is not signed in with ChatGPT. Run `codex login` and try again."
    );
    let token = result["authToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .context(
            "Codex could not provide a ChatGPT access token. Run `codex login` and try again.",
        )?;
    Ok((token, version))
}

fn client_version(user_agent: &str) -> Option<&str> {
    let (_, version) = user_agent
        .split_ascii_whitespace()
        .next()?
        .split_once('/')?;
    let version = version.split(['-', '+']).next()?;
    let mut parts = version.split('.');
    (parts.clone().count() == 3
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    .then_some(version)
}

async fn rpc_result(output: &mut (impl AsyncBufRead + Unpin), id: u64) -> Result<Value> {
    let mut line = Vec::new();
    while output.read_until(b'\n', &mut line).await? != 0 {
        if let Ok(mut message) = serde_json::from_slice::<Value>(&line) {
            if message["id"].as_u64() == Some(id) {
                return message
                    .get_mut("result")
                    .map(Value::take)
                    .context("Codex app-server rejected the authentication request");
            }
        }
        line.clear();
    }
    anyhow::bail!("Codex app-server exited before reporting its authentication status")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_requires_advertised_daybreak_and_ultrafast_for_each_model() {
        let catalog: Catalog = serde_json::from_value(json!({"models":[
            {"slug":"eligible","available_access_programs":{"cyber":["standard","daybreak_blue"]},
                "service_tiers":[{"id":"priority"},{"id":"ultrafast"}]},
            {"slug":"standard","available_access_programs":{"cyber":["standard","daybreak_red"]},
                "service_tiers":[{"id":"priority"}]},
            {"slug":"missing-metadata"}
        ]}))
        .unwrap();
        assert!(
            catalog
                .check_options("eligible", true, Some("ultrafast"))
                .is_ok()
        );
        assert!(catalog.check_options("standard", true, None).is_err());
        assert!(
            catalog
                .check_options("standard", false, Some("ultrafast"))
                .is_err()
        );
        assert!(
            catalog
                .check_options("missing-metadata", true, None)
                .is_err()
        );
        assert!(catalog.check_options("unknown", true, None).is_err());
        assert_eq!(
            routing_hint("eligible", Some("ultrafast")).as_deref(),
            Some("model=eligible;tier=ultrafast")
        );
        assert!(routing_hint("model;tier=priority", None).is_none());
    }

    #[test]
    fn catalog_uses_the_installed_codex_client_version() {
        assert_eq!(client_version("ratio/1.173.0 (Linux)"), Some("1.173.0"));
        assert_eq!(client_version("ratio/1.173.0-alpha.5"), Some("1.173.0"));
        assert_eq!(client_version("ratio/not-a-version"), None);
    }

    #[test]
    fn catalog_defaults_to_the_first_usable_visible_model() {
        let catalog: Catalog = serde_json::from_value(json!({"models":[
            {"slug":"hidden","visibility":"hide","context_window":100000},
            {"slug":"incomplete","visibility":"list"},
            {"slug":"available","visibility":"list","context_window":250000,"default_reasoning_level":"medium"},
            {"slug":"another","visibility":"list","context_window":150000}
        ]}))
        .unwrap();
        assert_eq!(catalog.default_model(), "available");
        assert_eq!(catalog.context_window("available"), Some(250000));
        assert_eq!(catalog.reasoning_effort("available"), Some("medium"));
        let fallback = Catalog::default();
        assert_eq!(fallback.default_model(), "gpt-6.2-sol");
        assert_eq!(fallback.context_window("gpt-6.2-sol"), Some(500000));
        assert_eq!(fallback.reasoning_effort("gpt-6.2-sol"), Some("low"));
    }

    fn workspace(id: &str, origin: Option<&str>, routing_override: Option<&str>) -> Workspace {
        Workspace {
            id: id.into(),
            workspace_backend_origin: origin.map(str::to_owned),
            account_routing_override: routing_override.map(str::to_owned),
        }
    }

    #[test]
    fn route_uses_the_signed_in_workspace() {
        let route = Route::from_accounts(
            Accounts {
                accounts: vec![
                    workspace("other", Some(NO_CONSTRAINT), Some(NO_CONSTRAINT)),
                    workspace(
                        "selected",
                        Some("https://residency.example:444"),
                        Some("us_cr"),
                    ),
                ],
            },
            "selected",
        )
        .unwrap();
        assert_eq!(
            route.endpoint.as_str(),
            "https://residency.example:444/backend-api/codex/responses"
        );
        assert_eq!(route.routing_override.unwrap(), "us_cr");
    }

    #[test]
    fn route_rejects_missing_ambiguous_or_invalid_workspace_data() {
        let selected = |origin, routing_override| workspace("selected", origin, routing_override);
        for accounts in [
            vec![workspace("other", Some(NO_CONSTRAINT), Some(NO_CONSTRAINT))],
            vec![
                selected(Some(NO_CONSTRAINT), Some(NO_CONSTRAINT)),
                selected(Some(NO_CONSTRAINT), Some(NO_CONSTRAINT)),
            ],
            vec![selected(None, Some(NO_CONSTRAINT))],
            vec![selected(Some(NO_CONSTRAINT), None)],
            vec![selected(Some(NO_CONSTRAINT), Some("unknown"))],
            vec![selected(Some("http://insecure.example"), Some("us"))],
            vec![selected(
                Some("https://name:password@residency.example"),
                Some("us"),
            )],
            vec![selected(Some("https://residency.example/path"), Some("us"))],
        ] {
            assert!(Route::from_accounts(Accounts { accounts }, "selected").is_err());
        }
    }
}
