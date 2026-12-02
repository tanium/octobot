use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use jsonwebtoken::EncodingKey;
use log::{error, info};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use serde_derive::{Deserialize, Serialize};
use std::collections::HashMap;
use time::format_description::well_known::Rfc3339;

use crate::errors::*;
use crate::github::Login;
use crate::github::models::*;
use crate::github::models_checks::*;
use crate::http_client::{BearerSource, HTTPClient, HttpError};
use crate::jwt;
use crate::metrics::Metrics;

#[async_trait]
pub trait Session: Send + Sync {
    fn bot_name(&self) -> &str;
    fn github_host(&self) -> &str;
    fn github_token(&self) -> &str;
    fn github_app_id(&self) -> Option<u32>;

    async fn get_pull_request(&self, owner: &str, repo: &str, number: u32) -> Result<PullRequest>;
    // `branch` is a head branch in `owner`'s own repo; fork PRs never match it.
    async fn get_pull_requests(
        &self,
        owner: &str,
        repo: &str,
        state: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<PullRequest>>;
    async fn get_pull_requests_by_commit(
        &self,
        owner: &str,
        repo: &str,
        commit: &str,
        head: Option<&str>,
    ) -> Result<Vec<PullRequest>>;
    async fn get_pull_request_files(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<PullRequestFile>>;

    async fn create_pull_request(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
    ) -> Result<PullRequest>;

    async fn get_pull_request_labels(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Label>>;

    async fn add_pull_request_labels(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        labels: Vec<String>,
    ) -> Result<()>;

    async fn get_pull_request_commits(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Commit>>;

    async fn get_pull_request_reviews(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Review>>;

    async fn assign_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        assignees: Vec<String>,
    ) -> Result<()>;

    async fn request_review(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        reviewers: Vec<String>,
    ) -> Result<()>;

    async fn comment_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        comment: &str,
    ) -> Result<()>;
    async fn create_branch(
        &self,
        owner: &str,
        repo: &str,
        branch_name: &str,
        sha: &str,
    ) -> Result<()>;
    async fn delete_branch(&self, owner: &str, repo: &str, branch_name: &str) -> Result<()>;
    async fn approve_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        commit_hash: &str,
        comment: Option<&str>,
    ) -> Result<()>;
    // The newest events of an issue or PR timeline, newest first. Pages are fetched
    // from the end until `enough` holds for the events so far, or the timeline runs out.
    async fn get_timeline_newest_first(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        enough: &(dyn for<'e> Fn(&'e [TimelineEvent]) -> bool + Send + Sync),
    ) -> Result<Vec<TimelineEvent>>;

    // checks api
    async fn get_suites(&self, pr: &PullRequest) -> Result<Vec<CheckSuite>>;
    async fn get_check_run(&self, pr: &PullRequest, id: u32) -> Result<CheckRun>;
    async fn create_check_run(&self, pr: &PullRequest, run: &CheckRun) -> Result<u32>;
    async fn update_check_run(
        &self,
        pr: &PullRequest,
        check_run_id: u32,
        run: &CheckRun,
    ) -> Result<()>;
    async fn get_team_members(&self, repo: &Repo, id: u32) -> Result<Vec<User>>;

    // webhoook
    async fn get_webhook_deliveries_since(
        &self,
        guid: &str,
        max_count: usize,
    ) -> Result<Vec<WebhookDelivery>>;
    async fn redeliver_webhook(&self, id: u32) -> Result<()>;
}

#[async_trait]
pub trait GithubSessionFactory: Send + Sync {
    async fn new_service_session(&self) -> Result<GithubSession>;
    async fn new_session(&self, owner: &str, repo: &str) -> Result<GithubSession>;
    async fn get_token_org(&self, org: &str) -> Result<String>;
    async fn get_token_repo(&self, owner: &str, repo: &str) -> Result<String>;
    /// The user's public SSH keys, one OpenSSH-format key per entry.
    async fn get_user_keys(&self, login: &Login) -> Result<Vec<String>>;
    fn bot_name(&self) -> String;
}

const PAGE_SIZE: usize = 100;

pub fn api_base(host: &str) -> String {
    if host == "github.com" {
        "https://api.github.com".to_string()
    } else {
        format!("https://{}/api/v3", host)
    }
}

// Refresh cached tokens early to allow for clock skew and in-flight use.
const TOKEN_EXPIRY_MARGIN: time::Duration = time::Duration::minutes(5);

struct CachedToken {
    installation_id: u32,
    token: String,
    expires_at: time::OffsetDateTime,
}

impl CachedToken {
    fn is_fresh(&self) -> bool {
        time::OffsetDateTime::now_utc() + TOKEN_EXPIRY_MARGIN < self.expires_at
    }
}

pub struct GithubApp {
    host: String,
    // Derived from `host` except in tests, which point it at a local mock server.
    api_base: String,
    app_id: u32,
    app_key: EncodingKey,
    app: Option<App>,
    metrics: Option<Arc<Metrics>>,
    tokens: Mutex<HashMap<String, CachedToken>>,
    // Unix seconds used to sign app JWTs; tests substitute their own.
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

pub struct GithubOauthApp {
    host: String,
    api_token: String,
    user: Option<User>,
    metrics: Option<Arc<Metrics>>,
}

impl GithubApp {
    pub async fn new(
        host: &str,
        app_id: u32,
        app_key: &[u8],
        metrics: Option<Arc<Metrics>>,
    ) -> Result<GithubApp> {
        let mut github = GithubApp {
            host: host.into(),
            api_base: api_base(host),
            app_id,
            app_key: jwt::encoding_key(app_key),
            app: None,
            metrics,
            tokens: Mutex::new(HashMap::new()),
            clock: Arc::new(jwt::unix_now),
        };

        github.app = Some(
            github
                .new_client()?
                .get("/app")
                .await
                .map_err(|e| anyhow!("Error authenticating to github with token: {}", e))?,
        );

        info!("Logged in as GithubApp {}", github.bot_name());

        Ok(github)
    }

    #[cfg(test)]
    fn new_for_test(api_base: &str, app_key: &[u8]) -> GithubApp {
        GithubApp {
            host: "github.test".into(),
            api_base: api_base.into(),
            app_id: 1,
            app_key: jwt::encoding_key(app_key),
            app: None,
            metrics: None,
            tokens: Mutex::new(HashMap::new()),
            clock: Arc::new(jwt::unix_now),
        }
    }

    fn new_client(&self) -> Result<HTTPClient> {
        let jwt_token = jwt::new_token(self.app_id, &self.app_key, (self.clock)())?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            reqwest::header::ACCEPT,
            "application/vnd.github.v3+json".parse().unwrap(),
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", jwt_token).parse().unwrap(),
        );

        let client = HTTPClient::new_with_headers(&self.api_base, headers)?;
        if let Some(ref m) = self.metrics {
            Ok(client.with_metrics(
                m.github_api_responses.clone(),
                m.github_api_duration.clone(),
            ))
        } else {
            Ok(client)
        }
    }

    async fn new_token(&self, installation_url: &str) -> Result<String> {
        // A stale entry still avoids the installation lookup: ids only change if
        // the app is reinstalled, which the retry below recovers from.
        let cached_id = {
            let tokens = self.tokens.lock().unwrap();
            match tokens.get(installation_url) {
                Some(t) if t.is_fresh() => return Ok(t.token.clone()),
                Some(t) => Some(t.installation_id),
                None => None,
            }
        };

        let client = self.new_client()?;

        let installation_id = match cached_id {
            Some(id) => id,
            None => {
                self.lookup_installation_id(&client, installation_url)
                    .await?
            }
        };

        match self
            .mint_token(&client, installation_url, installation_id)
            .await
        {
            Err(e) if cached_id.is_some() => {
                // The cached id may be stale (e.g. app reinstalled): evict it and
                // retry once with a fresh installation lookup.
                info!(
                    "Token mint failed for cached installation id {} ({}); retrying with fresh lookup",
                    installation_id, e
                );
                self.tokens.lock().unwrap().remove(installation_url);
                let installation_id = self
                    .lookup_installation_id(&client, installation_url)
                    .await?;
                self.mint_token(&client, installation_url, installation_id)
                    .await
            }
            result => result,
        }
    }

    async fn lookup_installation_id(
        &self,
        client: &HTTPClient,
        installation_url: &str,
    ) -> Result<u32> {
        // All we care about for now is the installation id
        #[derive(Deserialize, Debug)]
        struct Installation {
            id: u32,
        }

        let installation: Installation = client.get(installation_url).await?;
        Ok(installation.id)
    }

    async fn mint_token(
        &self,
        client: &HTTPClient,
        installation_url: &str,
        installation_id: u32,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct AccessToken {
            token: String,
            expires_at: String,
        }

        // Get a new access token for this id
        let token: AccessToken = client
            .post(
                &format!("/app/installations/{}/access_tokens", installation_id),
                &String::new(),
            )
            .await?;

        // The token is valid either way; an unparseable expiry only means we can't cache it.
        match time::OffsetDateTime::parse(&token.expires_at, &Rfc3339) {
            Ok(expires_at) => {
                self.tokens.lock().unwrap().insert(
                    installation_url.to_string(),
                    CachedToken {
                        installation_id,
                        token: token.token.clone(),
                        expires_at,
                    },
                );
            }
            Err(e) => error!(
                "Failed to parse access token expires_at '{}': {}",
                token.expires_at, e
            ),
        }
        Ok(token.token)
    }
}

#[async_trait]
impl GithubSessionFactory for GithubApp {
    fn bot_name(&self) -> String {
        format!(
            "{}[bot]",
            self.app.clone().map(|a| a.name).unwrap_or_default()
        )
    }

    async fn get_token_org(&self, org: &str) -> Result<String> {
        self.new_token(&format!("/orgs/{}/installation", org)).await
    }

    async fn get_token_repo(&self, owner: &str, repo: &str) -> Result<String> {
        self.new_token(&format!("/repos/{}/{}/installation", owner, repo))
            .await
    }

    // The app's JWT only reaches /app endpoints, but any installation's token can read a
    // user's public keys.
    async fn get_user_keys(&self, login: &Login) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Installation {
            id: u32,
        }

        let installations: Vec<Installation> = self
            .new_client()?
            .get("/app/installations?per_page=1")
            .await?;
        let installation = installations
            .first()
            .ok_or_else(|| anyhow!("GitHub app has no installations"))?;
        let token = self
            .new_token(&format!("/app/installations/{}", installation.id))
            .await?;
        GithubSession::new(
            &self.host,
            &self.bot_name(),
            &token,
            Some(self.app_id),
            self.metrics.clone(),
        )?
        .get_user_keys(login)
        .await
    }

    async fn new_session(&self, owner: &str, repo: &str) -> Result<GithubSession> {
        GithubSession::new(
            &self.host,
            &self.bot_name(),
            &self.get_token_repo(owner, repo).await?,
            Some(self.app_id),
            self.metrics.clone(),
        )
    }

    async fn new_service_session(&self) -> Result<GithubSession> {
        let app_id = self.app_id;
        let app_key = self.app_key.clone();
        let clock = self.clock.clone();
        GithubSession::with_api_base(
            &self.host,
            &self.api_base,
            &self.bot_name(),
            SessionAuth::AppJwt(Arc::new(move || jwt::new_token(app_id, &app_key, clock()))),
            Some(self.app_id),
            self.metrics.clone(),
        )
    }
}

impl GithubOauthApp {
    pub async fn new(
        host: &str,
        api_token: &str,
        metrics: Option<Arc<Metrics>>,
    ) -> Result<GithubOauthApp> {
        let mut github = GithubOauthApp {
            host: host.into(),
            api_token: api_token.into(),
            user: None,
            metrics,
        };

        github.user = Some(
            github
                .new_session("", "")
                .await?
                .client
                .get::<User>("/user")
                .await
                .map_err(|e| anyhow!("Error authenticating to github with token: {}", e))?,
        );

        info!("Logged in as OAuth app {}", github.bot_name());

        Ok(github)
    }
}

#[async_trait]
impl GithubSessionFactory for GithubOauthApp {
    fn bot_name(&self) -> String {
        self.user
            .clone()
            .map(|a| a.login().into())
            .unwrap_or_default()
    }

    async fn get_token_org(&self, _org: &str) -> Result<String> {
        Ok(self.api_token.clone())
    }

    async fn get_token_repo(&self, _owner: &str, _repo: &str) -> Result<String> {
        Ok(self.api_token.clone())
    }

    async fn new_session(&self, _owner: &str, _repo: &str) -> Result<GithubSession> {
        GithubSession::new(
            &self.host,
            &self.bot_name(),
            &self.api_token,
            None,
            self.metrics.clone(),
        )
    }

    async fn new_service_session(&self) -> Result<GithubSession> {
        return self.new_session("", "").await;
    }

    async fn get_user_keys(&self, login: &Login) -> Result<Vec<String>> {
        self.new_service_session().await?.get_user_keys(login).await
    }
}

pub struct GithubSession {
    client: HTTPClient,
    host: String,
    // Empty for app JWT sessions, which cannot authenticate git.
    token: String,
    bot_name: String,
    app_id: Option<u32>,
}

enum SessionAuth {
    Token(String),
    // App JWTs expire within minutes, so each request signs a fresh one.
    AppJwt(BearerSource),
}

impl GithubSession {
    pub fn new(
        host: &str,
        bot_name: &str,
        token: &str,
        app_id: Option<u32>,
        metrics: Option<Arc<Metrics>>,
    ) -> Result<GithubSession> {
        GithubSession::with_api_base(
            host,
            &api_base(host),
            bot_name,
            SessionAuth::Token(token.to_string()),
            app_id,
            metrics,
        )
    }

    // `api_base` differs from the host's only in tests, which point it at a local mock server.
    fn with_api_base(
        host: &str,
        api_base: &str,
        bot_name: &str,
        auth: SessionAuth,
        app_id: Option<u32>,
        metrics: Option<Arc<Metrics>>,
    ) -> Result<GithubSession> {
        let mut headers = reqwest::header::HeaderMap::new();

        let accept_headers = [
            // standard header
            "application/vnd.github.v3+json",
            // timeline api
            "application/vnd.github.mockingbird-preview",
            // draft PRs
            "application/vnd.github.shadow-cat-preview+json",
            // checks API
            "application/vnd.github.antiope-preview+json",
        ]
        .join(",");

        headers.append(
            reqwest::header::ACCEPT,
            accept_headers.as_str().parse().unwrap(),
        );

        let (client, token) = match auth {
            SessionAuth::Token(token) => {
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", token).parse().unwrap(),
                );
                (HTTPClient::new_with_headers(api_base, headers)?, token)
            }
            SessionAuth::AppJwt(bearer) => (
                HTTPClient::new_with_headers(api_base, headers)?.with_bearer_source(bearer),
                String::new(),
            ),
        };
        let client = match metrics {
            None => client,
            Some(ref m) => client.with_metrics(
                m.github_api_responses.clone(),
                m.github_api_duration.clone(),
            ),
        };

        Ok(GithubSession {
            client,
            bot_name: bot_name.to_string(),
            host: host.to_string(),
            token,
            app_id,
        })
    }

    async fn get_user_keys(&self, login: &Login) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Key {
            key: String,
        }

        let keys: Vec<Key> = match self.client.get(&format!("/users/{}/keys", login)).await {
            Ok(keys) => keys,
            // A deleted or renamed login has no keys.
            Err(e)
                if e.downcast_ref::<HttpError>()
                    .is_some_and(|e| e.status == reqwest::StatusCode::NOT_FOUND) =>
            {
                vec![]
            }
            Err(e) => bail!("Error getting keys for user {}: {}", login, e),
        };
        Ok(keys.into_iter().map(|k| k.key).collect())
    }

    async fn do_get_pull_requests(
        &self,
        head: Option<&str>,
        paging_url: &str,
        err_fmt: &str,
    ) -> Result<Vec<PullRequest>> {
        Ok(self
            .get_all_pages::<PullRequest>(paging_url)
            .await
            .map_err(|e| anyhow!("{}: {}", err_fmt, e))?
            .into_iter()
            .filter(|p| match head {
                Some(head) => p.head.ref_name == head || p.head.sha == head,
                None => true,
            })
            .collect())
    }

    // GitHub marks every page but the last with a `Link: rel="next"` header. Page
    // sizes are no signal: some endpoints return short pages before the end.
    async fn get_all_pages<T>(&self, url: &str) -> Result<Vec<T>>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let mut items = vec![];
        let mut next = Some(url.to_string());
        while let Some(url) = next {
            let res = self.client.get_raw(&url).await?;
            next = self.page_link(&res, "next");
            let page: Vec<T> = self.client.parse_json(res).await?;
            items.extend(page);
        }
        Ok(items)
    }

    // Walks back from the `last` page by `prev` links. The first page is fetched
    // first to learn where the last one is, so it is kept rather than fetched again.
    async fn get_pages_newest_first<T>(
        &self,
        url: &str,
        enough: &(dyn Fn(&[T]) -> bool + Send + Sync),
    ) -> Result<Vec<T>>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let res = self.client.get_raw(url).await?;
        let mut prev = self.page_link(&res, "last");
        let first_page: Vec<T> = self.client.parse_json(res).await?;

        let mut items = vec![];
        while let Some(url) = prev {
            if page_number(&url) == Some(1) {
                break;
            }
            let res = self.client.get_raw(&url).await?;
            prev = self.page_link(&res, "prev");
            let page: Vec<T> = self.client.parse_json(res).await?;
            items.extend(page.into_iter().rev());
            if enough(&items) {
                return Ok(items);
            }
        }
        items.extend(first_page.into_iter().rev());
        Ok(items)
    }

    // Links are absolute; a relative path keeps every page under its route in the
    // request metrics.
    fn page_link(&self, res: &reqwest::Response, rel: &str) -> Option<String> {
        let link = parse_link(res, rel)?;
        match link.strip_prefix(&self.client.api_base) {
            Some(path) => Some(path.to_string()),
            None => Some(link),
        }
    }
}

fn page_number(url: &str) -> Option<u32> {
    url.split(['?', '&'])
        .find_map(|param| param.strip_prefix("page="))
        .and_then(|page| page.parse().ok())
}

#[async_trait]
impl Session for GithubSession {
    fn bot_name(&self) -> &str {
        &self.bot_name
    }

    fn github_host(&self) -> &str {
        &self.host
    }

    fn github_token(&self) -> &str {
        &self.token
    }

    fn github_app_id(&self) -> Option<u32> {
        self.app_id
    }

    async fn get_pull_request(&self, owner: &str, repo: &str, number: u32) -> Result<PullRequest> {
        self.client
            .get(&format!("repos/{}/{}/pulls/{}", owner, repo, number))
            .await
            .map_err(|e| anyhow!("Error looking up PR: {}/{} #{}: {}", owner, repo, number, e))
    }

    async fn get_pull_requests(
        &self,
        owner: &str,
        repo: &str,
        state: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        // GitHub's head filter takes `owner:branch`.
        let head_filter = branch
            .map(|b| utf8_percent_encode(&format!("{}:{}", owner, b), NON_ALPHANUMERIC).to_string())
            .unwrap_or_default();
        let paging_url = &format!(
            "repos/{}/{}/pulls?state={}&head={}&per_page={}",
            owner,
            repo,
            state.unwrap_or(""),
            head_filter,
            PAGE_SIZE,
        );
        let err_fmt = &format!("Error looking up PRs for commit: {}/{}", owner, repo);
        return self.do_get_pull_requests(branch, paging_url, err_fmt).await;
    }

    async fn get_pull_requests_by_commit(
        &self,
        owner: &str,
        repo: &str,
        commit: &str,
        head: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        let paging_url = &format!(
            "repos/{}/{}/commits/{}/pulls?head={}&per_page={}",
            owner,
            repo,
            commit,
            head.unwrap_or(""),
            PAGE_SIZE,
        );
        let err_fmt = &format!(
            "Error looking up PRs for commit: {}/{}/{}",
            owner, repo, commit
        );
        return self.do_get_pull_requests(head, paging_url, err_fmt).await;
    }

    async fn get_pull_request_files(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<PullRequestFile>> {
        self.client
            .get(&format!("repos/{}/{}/pulls/{}/files", owner, repo, number))
            .await
            .map_err(|e| {
                anyhow!(
                    "Error looking up files for PR: {}/{} #{}: {}",
                    owner,
                    repo,
                    number,
                    e
                )
            })
    }

    async fn create_pull_request(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
    ) -> Result<PullRequest> {
        #[derive(Serialize)]
        struct CreatePR {
            title: String,
            body: String,
            head: String,
            base: String,
        }
        let pr = CreatePR {
            title: title.to_string(),
            body: body.to_string(),
            head: head.to_string(),
            base: base.to_string(),
        };

        self.client
            .post(&format!("repos/{}/{}/pulls", owner, repo), &pr)
            .await
    }

    async fn get_pull_request_labels(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Label>> {
        self.get_all_pages(&format!(
            "repos/{}/{}/issues/{}/labels?per_page={}",
            owner, repo, number, PAGE_SIZE,
        ))
        .await
        .map_err(|e| {
            anyhow!(
                "error looking up pr labels: {}/{} #{}: {}",
                owner,
                repo,
                number,
                e
            )
        })
    }

    async fn add_pull_request_labels(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        labels: Vec<String>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct AddLabels {
            labels: Vec<String>,
        }

        let body = AddLabels { labels };

        self.client
            .post_void(
                &format!("repos/{}/{}/issues/{}/labels", owner, repo, number),
                &body,
            )
            .await
            .map_err(|e| anyhow!("Error adding label: {}/{} #{}: {}", owner, repo, number, e))
    }

    async fn get_pull_request_commits(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Commit>> {
        self.get_all_pages(&format!(
            "repos/{}/{}/pulls/{}/commits?per_page={}",
            owner, repo, number, PAGE_SIZE,
        ))
        .await
        .map_err(|e| {
            anyhow!(
                "Error looking up PR commits: {}/{} #{}: {}",
                owner,
                repo,
                number,
                e
            )
        })
    }

    async fn get_pull_request_reviews(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
    ) -> Result<Vec<Review>> {
        self.get_all_pages(&format!(
            "repos/{}/{}/pulls/{}/reviews?per_page={}",
            owner, repo, number, PAGE_SIZE
        ))
        .await
        .map_err(|e| {
            anyhow!(
                "Error looking up PR reviews: {}/{} #{}: {}",
                owner,
                repo,
                number,
                e
            )
        })
    }

    async fn assign_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        assignees: Vec<String>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct AssignPR {
            assignees: Vec<String>,
        }

        let body = AssignPR { assignees };

        self.client
            .post_void(
                &format!("repos/{}/{}/issues/{}/assignees", owner, repo, number),
                &body,
            )
            .await
            .map_err(|e| anyhow!("Error assigning PR: {}/{} #{}: {}", owner, repo, number, e))
    }

    async fn request_review(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        reviewers: Vec<String>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct ReviewPR {
            reviewers: Vec<String>,
        }

        let body = ReviewPR { reviewers };

        self.client
            .post_void(
                &format!(
                    "repos/{}/{}/pulls/{}/requested_reviewers",
                    owner, repo, number
                ),
                &body,
            )
            .await
            .map_err(|e| {
                anyhow!(
                    "Error requesting review for PR: {}/{} #{}: {}",
                    owner,
                    repo,
                    number,
                    e
                )
            })
    }

    async fn comment_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        comment: &str,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct CommentPR {
            body: String,
        }
        let body = CommentPR {
            body: comment.to_string(),
        };

        self.client
            .post_void(
                &format!("repos/{}/{}/issues/{}/comments", owner, repo, number),
                &body,
            )
            .await
            .map_err(|e| {
                anyhow!(
                    "Error commenting on PR: {}/{} #{}: {}",
                    owner,
                    repo,
                    number,
                    e
                )
            })
    }

    async fn create_branch(
        &self,
        owner: &str,
        repo: &str,
        branch_name: &str,
        sha: &str,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct CreateRef {
            #[serde(rename = "ref")]
            ref_name: String,
            sha: String,
        }

        let body = CreateRef {
            ref_name: format!("refs/heads/{}", branch_name),
            sha: sha.into(),
        };

        self.client
            .post_void(&format!("repos/{}/{}/git/refs", owner, repo), &body)
            .await
            .map_err(|e| {
                anyhow!(
                    "Error creating branch {}/{} {}, {}: {}",
                    owner,
                    repo,
                    branch_name,
                    sha,
                    e
                )
            })
    }

    async fn delete_branch(&self, owner: &str, repo: &str, branch_name: &str) -> Result<()> {
        self.client
            .delete_void(&format!(
                "repos/{}/{}/git/refs/heads/{}",
                owner, repo, branch_name
            ))
            .await
            .map_err(|e| {
                anyhow!(
                    "Error deleting branch {}/{} {}: {}",
                    owner,
                    repo,
                    branch_name,
                    e
                )
            })
    }

    async fn approve_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        commit_hash: &str,
        comment: Option<&str>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct ReviewReq {
            body: String,
            event: String,
            commit_id: String,
        }

        let body = ReviewReq {
            body: comment.unwrap_or("").into(),
            event: "APPROVE".into(),
            // Require the commit hash here as well to make sure we avoid a race condition and are
            // approving the right commit.
            commit_id: commit_hash.into(),
        };

        self.client
            .post_void(
                &format!("repos/{}/{}/pulls/{}/reviews", owner, repo, number),
                &body,
            )
            .await
            .map_err(|e| anyhow!("Error approving PR {}/{} #{}: {}", owner, repo, number, e))
    }

    async fn get_timeline_newest_first(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        enough: &(dyn for<'e> Fn(&'e [TimelineEvent]) -> bool + Send + Sync),
    ) -> Result<Vec<TimelineEvent>> {
        self.get_pages_newest_first::<TimelineEvent>(
            &format!(
                "repos/{}/{}/issues/{}/timeline?per_page={}",
                owner, repo, number, PAGE_SIZE
            ),
            enough,
        )
        .await
        .map_err(|e| {
            anyhow!(
                "Error getting timeline for PR: {}/{} #{}: {}",
                owner,
                repo,
                number,
                e
            )
        })
    }

    async fn get_suites(&self, pr: &PullRequest) -> Result<Vec<CheckSuite>> {
        #[derive(Deserialize)]
        pub struct CheckSuiteList {
            pub check_suites: Vec<CheckSuite>,
        }

        let app_id = match self.app_id {
            Some(id) => id,
            None => {
                return Err(anyhow!("get_suites only supported for GitHub Apps"));
            }
        };

        self.client
            .get::<CheckSuiteList>(&format!(
                "/repos/{}/commits/{}/check-suites?app_id={}",
                pr.base.repo.full_name, pr.head.sha, app_id
            ))
            .await
            .map(|list| list.check_suites)
            .map_err(|e| {
                anyhow!(
                    "Error getting suites for {} {}: {}",
                    pr.base.repo.full_name,
                    pr.head.sha,
                    e
                )
            })
    }

    async fn get_check_run(&self, pr: &PullRequest, id: u32) -> Result<CheckRun> {
        self.client
            .get(&format!(
                "/repos/{}/check-runs/{}",
                pr.base.repo.full_name, id
            ))
            .await
            .map_err(|e| {
                anyhow!(
                    "Error getting check run #{} for {}: {}",
                    id,
                    pr.base.repo.full_name,
                    e
                )
            })
    }

    async fn create_check_run(&self, pr: &PullRequest, run: &CheckRun) -> Result<u32> {
        #[derive(Deserialize, Serialize, Clone, Debug)]
        pub struct Resp {
            pub id: u32,
        }

        self.client
            .post::<Resp, CheckRun>(
                &format!("/repos/{}/check-runs", pr.base.repo.full_name),
                run,
            )
            .await
            .map_err(|e| {
                anyhow!(
                    "Error creating check run for {}: {}",
                    pr.base.repo.full_name,
                    e
                )
            })
            .map(|r| r.id)
    }

    async fn update_check_run(
        &self,
        pr: &PullRequest,
        check_run_id: u32,
        run: &CheckRun,
    ) -> Result<()> {
        self.client
            .client
            .patch(format!(
                "{}/repos/{}/check-runs/{}",
                self.client.api_base, pr.base.repo.full_name, check_run_id
            ))
            .json(&run)
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Error updating check run #{} for {}: {}\n\nPayload: {:#?}",
                    check_run_id,
                    pr.base.repo.full_name,
                    e,
                    run
                )
            })?
            .error_for_status()?;
        Ok(())
    }

    async fn get_team_members(&self, repo: &Repo, team_id: u32) -> Result<Vec<User>> {
        self.client
            .get(&format!(
                "/organizations/{}/team/{}/members",
                repo.owner.id, team_id
            ))
            .await
            .map_err(|e| {
                anyhow!(
                    "Error looking up team members {} for repo {}: {}",
                    team_id,
                    repo.full_name,
                    e
                )
            })
    }

    async fn get_webhook_deliveries_since(
        &self,
        guid: &str,
        max_count: usize,
    ) -> Result<Vec<WebhookDelivery>> {
        if self.app_id.is_none() {
            bail!("Only supported for GitHub Apps");
        }

        let mut next_cursor = None;

        let mut result = vec![];

        loop {
            let mut url = String::from("/app/hook/deliveries?per_page=100");
            if let Some(next_cursor) = next_cursor {
                url += &format!("&cursor={}", next_cursor);
            }

            let res = self.client.get_raw(&url).await?;
            next_cursor = parse_next_cursor(&res);
            let results: Vec<WebhookDelivery> = self.client.parse_json(res).await?;

            let done = results.iter().any(|d| d.guid == guid);

            result.extend(results);

            if done || next_cursor.is_none() {
                break;
            } else if result.len() >= max_count {
                log::error!(
                    "Failed to find webhook guid {} after finding {} entries",
                    guid,
                    result.len()
                );
                break;
            }
        }

        return Ok(result);
    }

    async fn redeliver_webhook(&self, id: u32) -> Result<()> {
        if self.app_id.is_none() {
            bail!("Only supported for GitHub Apps");
        }
        let body: Option<&String> = None;

        self.client
            .post_void_opt(&format!("/app/hook/deliveries/{}/attempts", id), body)
            .await
    }
}

fn parse_link_header(value: &str) -> HashMap<String, String> {
    let re = Regex::new(r#"(<([^>]+)>; rel="(\w+)")"#).unwrap();
    let mut result = HashMap::new();

    for c in re.captures_iter(value) {
        result.insert(c[3].into(), c[2].into());
    }

    result
}

fn parse_link(res: &reqwest::Response, rel: &str) -> Option<String> {
    let value = res.headers().get(reqwest::header::LINK)?;
    parse_link_header(value.to_str().unwrap_or("")).remove(rel)
}

fn parse_next_cursor(res: &reqwest::Response) -> Option<String> {
    let url = url::Url::parse(&parse_link(res, "next")?).ok()?;
    url.query_pairs()
        .find(|(key, _)| key == "cursor")
        .map(|(_, value)| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cached_token_freshness() {
        let token = |offset: time::Duration| CachedToken {
            installation_id: 1,
            token: "t".into(),
            expires_at: time::OffsetDateTime::now_utc() + offset,
        };

        assert!(token(time::Duration::hours(1)).is_fresh());
        assert!(!token(time::Duration::minutes(4)).is_fresh());
        assert!(!token(time::Duration::minutes(-10)).is_fresh());
    }

    // Throwaway key used only to sign JWTs in tests; generated once per test run.
    fn test_app_key() -> &'static [u8] {
        static KEY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        KEY.get_or_init(|| {
            openssl::rsa::Rsa::generate(2048)
                .unwrap()
                .private_key_to_pem()
                .unwrap()
        })
    }

    const INSTALLATION_PATH: &str = "/repos/some-org/some-repo/installation";

    fn expires_in(offset: time::Duration) -> String {
        (time::OffsetDateTime::now_utc() + offset)
            .format(&Rfc3339)
            .unwrap()
    }

    fn token_body(token: &str, expires_at: &str) -> String {
        format!(
            r#"{{"token": "{}", "expires_at": "{}"}}"#,
            token, expires_at
        )
    }

    fn session_for_test(api_base: &str) -> GithubSession {
        GithubSession::with_api_base(
            "github.test",
            api_base,
            "bot",
            SessionAuth::Token("token".into()),
            None,
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_webhook_deliveries_include_the_last_page() {
        let mut server = mockito::Server::new_async().await;
        let _page = server
            .mock("GET", "/app/hook/deliveries?per_page=100")
            .with_body(
                r#"[{"id": 1, "guid": "abc", "redelivery": false, "status_code": 200,
                     "delivered_at": "2026-01-01T00:00:00Z"}]"#,
            )
            .create_async()
            .await;
        let session = GithubSession::with_api_base(
            "github.test",
            &server.url(),
            "bot",
            SessionAuth::Token("token".into()),
            Some(1),
            None,
        )
        .unwrap();

        let deliveries = session
            .get_webhook_deliveries_since("abc", 10)
            .await
            .unwrap();

        assert_eq!(
            vec!["abc"],
            deliveries.iter().map(|d| &d.guid).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn test_get_user_keys() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/users/joe/keys")
            .with_body(r#"[{"id": 1, "key": "ssh-ed25519 AAAA"}]"#)
            .create_async()
            .await;

        let keys = session_for_test(&server.url())
            .get_user_keys(&Login::parse("joe").unwrap())
            .await
            .unwrap();
        assert_eq!(vec!["ssh-ed25519 AAAA".to_string()], keys);
    }

    #[tokio::test]
    async fn test_get_user_keys_for_missing_user_is_empty() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/users/joe/keys")
            .with_status(404)
            .create_async()
            .await;

        let keys = session_for_test(&server.url())
            .get_user_keys(&Login::parse("joe").unwrap())
            .await
            .unwrap();
        assert!(keys.is_empty());
    }

    #[tokio::test]
    async fn test_get_user_keys_fails_on_server_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/users/joe/keys")
            .with_status(500)
            .create_async()
            .await;

        let result = session_for_test(&server.url())
            .get_user_keys(&Login::parse("joe").unwrap())
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_new_token_caches_until_expiry() {
        let mut server = mockito::Server::new_async().await;
        let app = GithubApp::new_for_test(&server.url(), test_app_key());

        let lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 42}"#)
            .expect(1)
            .create_async()
            .await;
        let mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_body(token_body("token-1", &expires_in(time::Duration::hours(1))))
            .expect(1)
            .create_async()
            .await;

        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-1", token);

        // Second session for the same repo is served entirely from cache.
        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-1", token);

        lookup.assert_async().await;
        mint.assert_async().await;
    }

    #[tokio::test]
    async fn test_new_token_refresh_reuses_installation_id() {
        let mut server = mockito::Server::new_async().await;
        let app = GithubApp::new_for_test(&server.url(), test_app_key());

        let lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 42}"#)
            .expect(1)
            .create_async()
            .await;
        // Expires within the freshness margin, so it is immediately stale.
        let mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_body(token_body(
                "token-1",
                &expires_in(time::Duration::minutes(1)),
            ))
            .expect(2)
            .create_async()
            .await;

        app.get_token_repo("some-org", "some-repo").await.unwrap();
        // The stale token forces a re-mint, but not a second installation lookup.
        app.get_token_repo("some-org", "some-repo").await.unwrap();

        lookup.assert_async().await;
        mint.assert_async().await;
    }

    #[tokio::test]
    async fn test_new_token_evicts_stale_installation_id() {
        let mut server = mockito::Server::new_async().await;
        let app = GithubApp::new_for_test(&server.url(), test_app_key());

        // Prime the cache with installation id 42 and an immediately-stale token.
        let lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 42}"#)
            .expect(1)
            .create_async()
            .await;
        let mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_body(token_body("token-1", &expires_in(time::Duration::ZERO)))
            .expect(1)
            .create_async()
            .await;

        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-1", token);
        lookup.remove_async().await;
        mint.remove_async().await;

        // The app was "reinstalled": id 42 is dead, a fresh lookup returns 43.
        let dead_mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let new_lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 43}"#)
            .expect(1)
            .create_async()
            .await;
        let new_mint = server
            .mock("POST", "/app/installations/43/access_tokens")
            .with_body(token_body("token-2", &expires_in(time::Duration::hours(1))))
            .expect(1)
            .create_async()
            .await;

        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-2", token);

        dead_mint.assert_async().await;
        new_lookup.assert_async().await;
        new_mint.assert_async().await;
    }

    #[tokio::test]
    async fn test_new_token_failed_retry_leaves_cache_evicted() {
        let mut server = mockito::Server::new_async().await;
        let app = GithubApp::new_for_test(&server.url(), test_app_key());

        // Prime the cache with installation id 42 and an immediately-stale token.
        let lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 42}"#)
            .expect(1)
            .create_async()
            .await;
        let mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_body(token_body("token-1", &expires_in(time::Duration::ZERO)))
            .expect(1)
            .create_async()
            .await;

        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-1", token);
        lookup.remove_async().await;
        mint.remove_async().await;

        // The mint fails and so does the retry's fresh lookup: the error must
        // propagate and the stale entry must stay evicted, not reappear.
        let dead_mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let failed_lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_status(500)
            .expect(1)
            .create_async()
            .await;

        app.get_token_repo("some-org", "some-repo")
            .await
            .unwrap_err();
        dead_mint.assert_async().await;
        failed_lookup.assert_async().await;
        dead_mint.remove_async().await;
        failed_lookup.remove_async().await;

        // The next call starts cold: a fresh lookup, not a mint against id 42.
        let new_lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 43}"#)
            .expect(1)
            .create_async()
            .await;
        let new_mint = server
            .mock("POST", "/app/installations/43/access_tokens")
            .with_body(token_body("token-2", &expires_in(time::Duration::hours(1))))
            .expect(1)
            .create_async()
            .await;

        let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
        assert_eq!("token-2", token);

        new_lookup.assert_async().await;
        new_mint.assert_async().await;
    }

    #[tokio::test]
    async fn test_new_token_unparseable_expiry_returns_token_uncached() {
        let mut server = mockito::Server::new_async().await;
        let app = GithubApp::new_for_test(&server.url(), test_app_key());

        // A bad expiry must not fail the mint; it only disables caching,
        // so the second call repeats both the lookup and the mint.
        let lookup = server
            .mock("GET", INSTALLATION_PATH)
            .with_body(r#"{"id": 42}"#)
            .expect(2)
            .create_async()
            .await;
        let mint = server
            .mock("POST", "/app/installations/42/access_tokens")
            .with_body(token_body("token-1", "not-a-timestamp"))
            .expect(2)
            .create_async()
            .await;

        for _ in 0..2 {
            let token = app.get_token_repo("some-org", "some-repo").await.unwrap();
            assert_eq!("token-1", token);
        }

        lookup.assert_async().await;
        mint.assert_async().await;
    }

    #[tokio::test]
    async fn test_service_session_outlives_jwt_lifetime() {
        let mut server = mockito::Server::new_async().await;
        let mut app = GithubApp::new_for_test(&server.url(), test_app_key());
        let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
        let clock = now.clone();
        app.clock = Arc::new(move || clock.load(std::sync::atomic::Ordering::SeqCst));

        // Stands in for GitHub: only a JWT that is unexpired right now is accepted.
        let server_now = now.clone();
        let redeliver = server
            .mock("POST", "/app/hook/deliveries/1/attempts")
            .match_request(move |req| {
                let Some(token) = req
                    .header("authorization")
                    .first()
                    .and_then(|h| h.to_str().ok())
                    .and_then(|h| h.strip_prefix("Bearer "))
                    .map(str::to_string)
                else {
                    return false;
                };
                let claims: serde_json::Value =
                    jsonwebtoken::dangerous::insecure_decode_claims(token).unwrap();
                claims["exp"].as_u64().unwrap()
                    > server_now.load(std::sync::atomic::Ordering::SeqCst)
            })
            .expect(2)
            .create_async()
            .await;

        let session = app.new_service_session().await.unwrap();
        session.redeliver_webhook(1).await.unwrap();

        now.fetch_add(60 * 60, std::sync::atomic::Ordering::SeqCst);
        session.redeliver_webhook(1).await.unwrap();

        redeliver.assert_async().await;
    }

    fn pr_for_branch(number: u32, branch: &str) -> PullRequest {
        let mut pr = PullRequest::new();
        pr.number = number;
        pr.head = BranchRef::new(branch);
        pr
    }

    #[tokio::test]
    async fn test_get_pull_requests_by_head_asks_for_one_branch() {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("GET", "/repos/some-org/some-repo/pulls")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("state".into(), "open".into()),
                mockito::Matcher::UrlEncoded("head".into(), "some-org:feat/a+b&c".into()),
            ]))
            .with_body(serde_json::to_string(&vec![pr_for_branch(7, "feat/a+b&c")]).unwrap())
            .expect(1)
            .create_async()
            .await;

        let prs = session_for_test(&server.url())
            .get_pull_requests("some-org", "some-repo", Some("open"), Some("feat/a+b&c"))
            .await
            .unwrap();

        assert_eq!(vec![7], prs.iter().map(|p| p.number).collect::<Vec<_>>());
        list.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_pull_request_labels_follows_next_link() {
        let mut server = mockito::Server::new_async().await;
        let path = "/repos/some-org/some-repo/issues/7/labels";
        let page1 = server
            .mock("GET", format!("{}?per_page=100", path).as_str())
            .with_header(
                "link",
                &format!(
                    r#"<{}{}?per_page=100&page=2>; rel="next""#,
                    server.url(),
                    path
                ),
            )
            .with_body(r#"[{"name":"first"}]"#)
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", format!("{}?per_page=100&page=2", path).as_str())
            .with_body(r#"[{"name":"second"}]"#)
            .expect(1)
            .create_async()
            .await;

        let labels = session_for_test(&server.url())
            .get_pull_request_labels("some-org", "some-repo", 7)
            .await
            .unwrap();

        assert_eq!(
            vec!["first", "second"],
            labels
                .iter()
                .map(|label| label.name.as_str())
                .collect::<Vec<_>>()
        );
        page1.assert_async().await;
        page2.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_pull_request_commits_follows_next_link_past_short_page() {
        let mut server = mockito::Server::new_async().await;
        let commit = Commit {
            sha: "abc".into(),
            html_url: String::new(),
            commit: CommitDetails {
                message: "msg".into(),
            },
            author: None,
        };
        let path = "/repos/some-org/some-repo/pulls/7/commits";
        let page1 = server
            .mock("GET", format!("{}?per_page=100", path).as_str())
            .with_header(
                "link",
                &format!(
                    r#"<{}{}?per_page=100&page=2>; rel="next""#,
                    server.url(),
                    path
                ),
            )
            .with_body(serde_json::to_string(&vec![commit.clone(); 1]).unwrap())
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", format!("{}?per_page=100&page=2", path).as_str())
            .with_body(serde_json::to_string(&vec![commit; 2]).unwrap())
            .expect(1)
            .create_async()
            .await;

        let commits = session_for_test(&server.url())
            .get_pull_request_commits("some-org", "some-repo", 7)
            .await
            .unwrap();

        assert_eq!(3, commits.len());
        page1.assert_async().await;
        page2.assert_async().await;
    }

    const TIMELINE_PATH: &str = "/repos/some-org/some-repo/issues/7/timeline";

    fn timeline_page(ids: std::ops::RangeInclusive<u32>) -> String {
        let events: Vec<String> = ids
            .map(|id| format!(r#"{{"id": {}, "event": "labeled"}}"#, id))
            .collect();
        format!("[{}]", events.join(","))
    }

    fn timeline_link(server: &mockito::Server, rels: &[(&str, u32)]) -> String {
        rels.iter()
            .map(|(rel, page)| {
                format!(
                    r#"<{}{}?per_page=100&page={}>; rel="{}""#,
                    server.url(),
                    TIMELINE_PATH,
                    page,
                    rel
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn event_ids(events: &[TimelineEvent]) -> Vec<u32> {
        events.iter().map(|e| e.id.unwrap()).collect()
    }

    // A three-page timeline: 1-100, 101-200, 201-250.
    async fn mock_timeline(server: &mut mockito::Server, expect: [usize; 3]) -> [mockito::Mock; 3] {
        let link1 = timeline_link(server, &[("next", 2), ("last", 3)]);
        let link2 = timeline_link(server, &[("prev", 1), ("next", 3), ("last", 3)]);
        let link3 = timeline_link(server, &[("prev", 2)]);
        [
            server
                .mock("GET", format!("{}?per_page=100", TIMELINE_PATH).as_str())
                .with_header("link", &link1)
                .with_body(timeline_page(1..=100))
                .expect(expect[0])
                .create_async()
                .await,
            server
                .mock(
                    "GET",
                    format!("{}?per_page=100&page=2", TIMELINE_PATH).as_str(),
                )
                .with_header("link", &link2)
                .with_body(timeline_page(101..=200))
                .expect(expect[1])
                .create_async()
                .await,
            server
                .mock(
                    "GET",
                    format!("{}?per_page=100&page=3", TIMELINE_PATH).as_str(),
                )
                .with_header("link", &link3)
                .with_body(timeline_page(201..=250))
                .expect(expect[2])
                .create_async()
                .await,
        ]
    }

    #[tokio::test]
    async fn test_get_timeline_newest_first_single_page() {
        let mut server = mockito::Server::new_async().await;
        let page = server
            .mock("GET", format!("{}?per_page=100", TIMELINE_PATH).as_str())
            .with_body(timeline_page(1..=3))
            .expect(1)
            .create_async()
            .await;

        let events = session_for_test(&server.url())
            .get_timeline_newest_first("some-org", "some-repo", 7, &|_| false)
            .await
            .unwrap();

        assert_eq!(vec![3, 2, 1], event_ids(&events));
        page.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_timeline_newest_first_stops_when_enough() {
        let mut server = mockito::Server::new_async().await;
        let pages = mock_timeline(&mut server, [1, 0, 1]).await;

        let events = session_for_test(&server.url())
            .get_timeline_newest_first("some-org", "some-repo", 7, &|events| {
                events.iter().any(|e| e.id == Some(230))
            })
            .await
            .unwrap();

        assert_eq!((201..=250).rev().collect::<Vec<_>>(), event_ids(&events));
        for page in pages {
            page.assert_async().await;
        }
    }

    #[tokio::test]
    async fn test_get_timeline_newest_first_reuses_first_page() {
        let mut server = mockito::Server::new_async().await;
        let pages = mock_timeline(&mut server, [1, 1, 1]).await;

        let events = session_for_test(&server.url())
            .get_timeline_newest_first("some-org", "some-repo", 7, &|_| false)
            .await
            .unwrap();

        assert_eq!((1..=250).rev().collect::<Vec<_>>(), event_ids(&events));
        for page in pages {
            page.assert_async().await;
        }
    }

    #[tokio::test]
    async fn test_get_pull_request_reviews_follows_next_link() {
        let mut server = mockito::Server::new_async().await;
        let path = "/repos/some-org/some-repo/pulls/7/reviews";
        let review = |id: u32| {
            format!(
                r#"{{"id": {}, "state": "DISMISSED", "html_url": "", "user": {{"id": 1, "login": "joe"}}, "commit_id": "abc"}}"#,
                id
            )
        };
        let page1 = server
            .mock("GET", format!("{}?per_page=100", path).as_str())
            .with_header(
                "link",
                &format!(
                    r#"<{}{}?per_page=100&page=2>; rel="next""#,
                    server.url(),
                    path
                ),
            )
            .with_body(format!("[{}]", review(1)))
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", format!("{}?per_page=100&page=2", path).as_str())
            .with_body(format!("[{}]", review(2)))
            .expect(1)
            .create_async()
            .await;

        let reviews = session_for_test(&server.url())
            .get_pull_request_reviews("some-org", "some-repo", 7)
            .await
            .unwrap();

        assert_eq!(vec![1, 2], reviews.iter().map(|r| r.id).collect::<Vec<_>>());
        assert_eq!(Some("abc"), reviews[0].commit_id.as_deref());
        page1.assert_async().await;
        page2.assert_async().await;
    }

    #[test]
    fn test_parse_link() {
        let link1 = r#"<https://git.example.com/?per_page=1&cursor=A>; rel="next""#;

        let parsed = parse_link_header(link1);
        assert_eq!(1, parsed.len());
        assert_eq!(
            "https://git.example.com/?per_page=1&cursor=A",
            parsed.get("next").unwrap()
        );
    }
}
