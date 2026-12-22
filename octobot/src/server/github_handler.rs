use std::collections;
use std::ops::{Add, Deref};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use hyper::{HeaderMap, Request, Response, StatusCode};
use log::{error, info};
use serde_json;

use octobot_events::Kind;
use octobot_lib::config::Config;
use octobot_lib::errors::Result;
use octobot_lib::github;
use octobot_lib::github::CommentLike;
use octobot_lib::jira;
use octobot_lib::metrics::{self, Metrics};
use octobot_ops::event_bus::EventBus;
use octobot_ops::force_push::{self, ForcePushRequest};
use octobot_ops::git_clone_manager::GitCloneManager;
use octobot_ops::github_markdown;
use octobot_ops::messenger::{self, Messenger, Participants};
use octobot_ops::pr_merge::{self, PRMergeRequest};
use octobot_ops::repo_version::{self, RepoVersionRequest};
use octobot_ops::review_group::{ReviewGroups, ReviewItem};
use octobot_ops::slack::{self, Slack, SlackAttachmentBuilder, SlackRequest};
use octobot_ops::util;
use octobot_ops::webhook_db::WebhookDatabase;
use octobot_ops::worker::{Jobs, TokioWorker, Worker};

use crate::http_util::{self, Body};
use crate::runtime;
use crate::server::commits_cache::CommitsCache;
use crate::server::github_verify::GithubWebhookVerifier;
use crate::server::http::Handler;
use crate::server::people_cache::PeopleCache;
use crate::server::requested_teams_cache::RequestedTeamsCache;
use crate::server::reviewers_cache::ReviewersCache;

pub struct GithubHandlerState {
    pub config: Arc<Config>,
    pub github_app: Arc<dyn github::api::GithubSessionFactory>,
    pub jira_session: Option<Arc<dyn jira::api::Session>>,
    jobs: Arc<Jobs>,
    pr_merge_worker: Arc<dyn Worker<PRMergeRequest>>,
    repo_version_worker: Arc<dyn Worker<RepoVersionRequest>>,
    force_push_worker: Arc<dyn Worker<ForcePushRequest>>,
    slack_worker: Arc<dyn Worker<SlackRequest>>,
    review_groups: Arc<ReviewGroups>,
    webhook_db: Arc<WebhookDatabase>,
    event_bus: Arc<EventBus>,
    metrics: Arc<Metrics>,
    git_clone_manager: Arc<GitCloneManager>,
    team_members_cache: Arc<TeamsCache>,
    reviewers_cache: Arc<ReviewersCache>,
    commits_cache: Arc<CommitsCache>,
    people_cache: Arc<PeopleCache>,
    requested_teams_cache: Arc<RequestedTeamsCache>,
}

pub struct GithubHandler {
    state: Arc<GithubHandlerState>,
}

pub struct GithubEventHandler {
    pub messenger: Messenger,
    pub config: Arc<Config>,
    pub event: String,
    pub data: github::HookBody,
    pub repository: github::Repo,
    pub action: String,
    pub github_session: Arc<dyn github::api::Session>,
    pub jira_session: Option<Arc<dyn jira::api::Session>>,
    pub pr_merge: Arc<dyn Worker<PRMergeRequest>>,
    pub repo_version: Arc<dyn Worker<RepoVersionRequest>>,
    pub force_push: Arc<dyn Worker<ForcePushRequest>>,
    pub team_members_cache: Arc<TeamsCache>,
    pub reviewers_cache: Arc<ReviewersCache>,
    pub commits_cache: Arc<CommitsCache>,
    pub people_cache: Arc<PeopleCache>,
    pub requested_teams_cache: Arc<RequestedTeamsCache>,
    pub metrics: Arc<Metrics>,
}

struct TeamCacheEntry {
    users: Vec<github::User>,
    expiry: Instant,
}

pub struct TeamsCache {
    members: Mutex<collections::HashMap<(u32, u32), TeamCacheEntry>>,
    ttl: Duration,
}

impl TeamsCache {
    pub fn new(ttl: Duration) -> TeamsCache {
        TeamsCache {
            members: Mutex::new(collections::HashMap::new()),
            ttl,
        }
    }

    pub fn insert(&self, repo: &github::Repo, team_id: u32, users: Vec<github::User>) {
        let mut hash = self.members.lock().unwrap();
        let entry = TeamCacheEntry {
            users,
            expiry: Instant::now().add(self.ttl),
        };
        hash.insert((repo.owner.id, team_id), entry);
    }

    pub fn get(&self, repo: &github::Repo, team_id: u32) -> Option<Vec<github::User>> {
        let key = (repo.owner.id, team_id);
        let mut hash = self.members.lock().unwrap();
        let entry = hash.get(&key)?;
        if Instant::now() > entry.expiry {
            hash.remove(&key);
            return None;
        }
        Some(entry.users.clone())
    }

    // Includes expired teams until they are next looked up.
    pub fn entry_count(&self) -> usize {
        self.members.lock().unwrap().len()
    }
}

const MAX_CONCURRENT_JOBS: usize = 20;
const MAX_COMMITS_FOR_JIRA_CONSIDERATION: usize = 20;

impl GithubHandlerState {
    pub fn new(
        config: Arc<Config>,
        github_app: Arc<dyn github::api::GithubSessionFactory>,
        jira_session: Option<Arc<dyn jira::api::Session>>,
        slack: Arc<Slack>,
        webhook_db: Arc<WebhookDatabase>,
        event_bus: Arc<EventBus>,
        metrics: Arc<Metrics>,
    ) -> GithubHandlerState {
        let git_clone_manager = Arc::new(GitCloneManager::new(github_app.clone(), config.clone()));

        let jobs = Jobs::new(
            runtime::new(MAX_CONCURRENT_JOBS, "jobs", metrics.clone()),
            metrics.clone(),
        );

        let slack_worker =
            TokioWorker::new_worker(jobs.clone(), "slack", slack::new_runner(slack.clone()));
        let pr_merge_worker = TokioWorker::new_worker(
            jobs.clone(),
            "backport",
            pr_merge::new_runner(
                config.clone(),
                github_app.clone(),
                git_clone_manager.clone(),
                slack_worker.clone(),
                metrics.clone(),
            ),
        );
        let repo_version_worker = TokioWorker::new_worker(
            jobs.clone(),
            "repo_version",
            repo_version::new_runner(
                config.clone(),
                github_app.clone(),
                jira_session.clone(),
                git_clone_manager.clone(),
                slack_worker.clone(),
                metrics.clone(),
            ),
        );
        let force_push_worker = TokioWorker::new_worker(
            jobs.clone(),
            "force_push",
            force_push::new_runner(
                github_app.clone(),
                git_clone_manager.clone(),
                metrics.clone(),
            ),
        );

        let review_groups = ReviewGroups::new(
            slack_worker.clone(),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );

        GithubHandlerState {
            config,
            github_app: github_app.clone(),
            jira_session: jira_session.clone(),
            jobs,
            pr_merge_worker,
            repo_version_worker,
            force_push_worker,
            slack_worker,
            review_groups,
            webhook_db,
            event_bus,
            metrics,
            git_clone_manager,
            team_members_cache: Arc::new(TeamsCache::new(Duration::from_secs(3600))),
            reviewers_cache: Arc::new(ReviewersCache::new(Duration::from_secs(3600))),
            commits_cache: Arc::new(CommitsCache::new(Duration::from_secs(30 * 60))),
            people_cache: Arc::new(PeopleCache::new(Duration::from_secs(3600))),
            requested_teams_cache: Arc::new(RequestedTeamsCache::new(Duration::from_secs(
                7 * 24 * 3600,
            ))),
        }
    }

    pub fn clean(&self) {
        let hour = Duration::from_secs(3600);
        let day = 24 * hour;

        self.git_clone_manager.clean(1 * day);
        self.reviewers_cache.clean();
        self.commits_cache.clean();
        self.people_cache.clean();
        self.requested_teams_cache.clean();

        let sizes = &self.metrics.github_cache_entries;
        sizes
            .with_label_values(&["teams"])
            .set(self.team_members_cache.entry_count() as f64);
        sizes
            .with_label_values(&["reviewers"])
            .set(self.reviewers_cache.entry_count() as f64);
        sizes
            .with_label_values(&["commits"])
            .set(self.commits_cache.entry_count() as f64);
        sizes
            .with_label_values(&["people"])
            .set(self.people_cache.entry_count() as f64);
        sizes
            .with_label_values(&["requested_teams"])
            .set(self.requested_teams_cache.entry_count() as f64);
        self.metrics
            .github_cached_commits
            .set(self.commits_cache.commit_count() as f64);

        if let Err(e) = self.webhook_db.clean(SystemTime::now() - (7 * day)) {
            log::error!("Failed to clean webhook db: {}", e);
        }
    }

    /// Sends held review DMs and waits for background jobs. Call once no more webhooks can
    /// arrive: reviews held after the flush are lost.
    /// Returns how many jobs were still running at the deadline.
    pub async fn shutdown(&self, deadline: Duration) -> usize {
        self.review_groups.flush_all();
        self.jobs.shutdown(deadline).await
    }
}

impl GithubHandler {
    pub fn new(
        config: Arc<Config>,
        github_app: Arc<dyn github::api::GithubSessionFactory>,
        jira_session: Option<Arc<dyn jira::api::Session>>,
        slack: Arc<Slack>,
        webhook_db: Arc<WebhookDatabase>,
        event_bus: Arc<EventBus>,
        metrics: Arc<Metrics>,
    ) -> Box<GithubHandler> {
        let state = GithubHandlerState::new(
            config,
            github_app,
            jira_session,
            slack,
            webhook_db,
            event_bus,
            metrics,
        );
        GithubHandler::from_state(Arc::new(state))
    }

    pub fn from_state(state: Arc<GithubHandlerState>) -> Box<GithubHandler> {
        Box::new(GithubHandler { state })
    }
}

#[async_trait::async_trait]
impl Handler for GithubHandler {
    async fn handle(&self, req: Request<Incoming>) -> Result<Response<Body>> {
        Ok(self.handle_ok(req).await)
    }

    async fn handle_ok(&self, req: Request<Incoming>) -> Response<Body> {
        let _scoped_count = metrics::scoped_inc(&self.state.metrics.current_webhook_count);

        let (parts, body) = req.into_parts();
        let body = body.collect().await.map(|b| b.to_bytes());
        self.state
            .receive(&parts.headers, body.map_err(Into::into))
            .await
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Handled,
    Ignored,
    /// A bad request
    Rejected,
    /// Octobot's own failure
    Failed,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Handled => "handled",
            Outcome::Ignored => "ignored",
            Outcome::Rejected => "rejected",
            Outcome::Failed => "failed",
        }
    }
}

impl GithubHandlerState {
    /// Handles one webhook delivery and counts its outcome.
    pub async fn receive(&self, headers: &HeaderMap, body: Result<Bytes>) -> Response<Body> {
        let (event, outcome, resp) = self.deliver(headers, body).await;
        // The signature covers only the body, so the event header is still the sender's
        // claim: only events octobot handles become label values.
        let event = match event.as_str() {
            "" => "",
            e if GithubEventHandler::handles(e) => e,
            _ => "other",
        };
        self.metrics
            .webhook_events
            .with_label_values(&[event, outcome.label()])
            .inc();
        resp
    }

    /// Returns the event, which stays empty until the signature is verified.
    async fn deliver(
        &self,
        headers: &HeaderMap,
        body: Result<Bytes>,
    ) -> (String, Outcome, Response<Body>) {
        let rejected = |resp| (String::new(), Outcome::Rejected, resp);

        let event_id;
        {
            let values = headers
                .get_all("x-github-delivery")
                .iter()
                .collect::<Vec<_>>();
            if values.len() != 1 {
                let msg = "Expected to find exactly one event id header";
                error!("{}", msg);
                return rejected(http_util::new_bad_req_resp(msg));
            }

            event_id = String::from_utf8_lossy(values[0].as_bytes()).into_owned();
        }

        // make sure event id is valid
        match self.webhook_db.maybe_record(&event_id) {
            Err(e) => {
                error!("Failed to record webhook event guid {}: {}", event_id, e);
            }
            Ok(true) => {
                log::trace!("Recorded new webhook event: {}", event_id);
            }
            Ok(false) => {
                let msg = format!("Duplicate webhook event: {}", event_id);
                error!("{}", msg);
                return rejected(http_util::new_bad_req_resp(msg));
            }
        };

        let event;
        {
            let values = headers.get_all("x-github-event").iter().collect::<Vec<_>>();
            if values.len() != 1 {
                let msg = "Expected to find exactly one event header";
                error!("{}", msg);
                return rejected(http_util::new_bad_req_resp(msg));
            }
            event = String::from_utf8_lossy(values[0].as_bytes()).into_owned();
        }

        let github_app = self.github_app.clone();
        let config = self.config.clone();
        let jira_session = self.jira_session.clone();
        let pr_merge = self.pr_merge_worker.clone();
        let repo_version = self.repo_version_worker.clone();
        let force_push = self.force_push_worker.clone();
        let slack = self.slack_worker.clone();

        let body = match body {
            Ok(b) => b,
            Err(e) => {
                error!("Error reading request body: {}", e);
                let msg = format!("Error reading request body: {}", e);
                return rejected(http_util::new_bad_req_resp(msg));
            }
        };

        let verifier = GithubWebhookVerifier {
            secret: config.github.webhook_secret.clone(),
        };
        if !verifier.is_req_valid(headers, &body) {
            return rejected(http_util::new_msg_resp(
                StatusCode::FORBIDDEN,
                "Invalid signature",
            ));
        }

        let reply = |outcome, resp| (event.clone(), outcome, resp);

        let data: github::HookBody = match serde_json::from_slice(&body) {
            Ok(h) => h,
            Err(e) => {
                error!(
                    "Error parsing json: {}\n---\n{}\n---\n",
                    e,
                    String::from_utf8_lossy(&body)
                );
                let msg = format!("Error parsing JSON: {}", e);
                return reply(Outcome::Rejected, http_util::new_bad_req_resp(msg));
            }
        };

        // Installation events have no repository, ignore
        let repository = match data.repository {
            Some(ref r) => r.clone(),
            None => {
                let resp = http_util::new_msg_resp(StatusCode::OK, "no repository, ignored");
                return reply(Outcome::Ignored, resp);
            }
        };

        // Bail before creating a session: unhandled events shouldn't cost API calls.
        if !GithubEventHandler::handles(&event) {
            let resp =
                http_util::new_msg_resp(StatusCode::OK, format!("Unhandled event: {}", event));
            return reply(Outcome::Ignored, resp);
        }

        let github_session = match github_app
            .new_session(repository.owner.login(), &repository.name)
            .await
        {
            // Note: this doesn't really need to be an Arc anymore...
            Ok(g) => Arc::new(g),
            Err(e) => {
                error!(
                    "Error creating a new github session for {}/{}: {}",
                    repository.owner.login(),
                    &repository.name,
                    e
                );
                let resp = http_util::new_bad_req_resp("Could not create github session");
                return reply(Outcome::Failed, resp);
            }
        };

        let action = match data.action {
            Some(ref a) => a.clone(),
            None => String::new(),
        };

        let mut messenger =
            messenger::new(config.clone(), slack).with_review_groups(self.review_groups.clone());
        // Other events never message people or publish hints.
        if let Some(kind) = Kind::from_event(&event) {
            messenger = messenger.with_events(self.event_bus.clone(), kind, &action);
        }

        let handler = GithubEventHandler {
            messenger,
            event: event.clone(),
            data,
            repository,
            action,
            config: config.clone(),
            github_session,
            jira_session,
            pr_merge,
            repo_version,
            force_push,
            team_members_cache: self.team_members_cache.clone(),
            reviewers_cache: self.reviewers_cache.clone(),
            commits_cache: self.commits_cache.clone(),
            people_cache: self.people_cache.clone(),
            requested_teams_cache: self.requested_teams_cache.clone(),
            metrics: self.metrics.clone(),
        };

        match handler.handle_event().await {
            Some((status, resp)) => reply(Outcome::Handled, http_util::new_msg_resp(status, resp)),
            None => {
                let resp =
                    http_util::new_msg_resp(StatusCode::OK, format!("Unhandled event: {}", event));
                reply(Outcome::Ignored, resp)
            }
        }
    }
}

type EventResponse = (StatusCode, String);

// Single source of truth for which webhook events are handled and by what:
// generates both `handles()` (checked before creating a session) and the
// dispatch in `handle_event`, so the two cannot drift apart.
macro_rules! github_event_handlers {
    ($( $event:literal => $handler:ident ),* $(,)?) => {
        pub fn handles(event: &str) -> bool {
            matches!(event, $( $event )|*)
        }

        async fn dispatch_event(&self) -> Option<EventResponse> {
            match self.event.as_str() {
                $( $event => Some(self.$handler().await), )*
                _ => None,
            }
        }
    };
}

impl GithubEventHandler {
    github_event_handlers! {
        "ping" => handle_ping,
        "pull_request" => handle_pr,
        "pull_request_review_comment" => handle_pr_review_comment,
        "pull_request_review" => handle_pr_review,
        "commit_comment" => handle_commit_comment,
        "issue_comment" => handle_issue_comment,
        "push" => handle_push,
        "check_suite" => handle_check_suite,
        "check_run" => handle_check_run,
    }

    pub async fn handle_event(&self) -> Option<EventResponse> {
        info!(
            "Received event: {}{}{}",
            self.event,
            if self.action.is_empty() { "" } else { "." },
            self.action
        );
        if let Some(ref pull_request) = self.data.pull_request {
            self.remember_pull_request(pull_request);
            if let Some(ref team) = self.data.requested_team {
                self.requested_teams_cache.add(
                    &self.repository,
                    pull_request.number,
                    std::slice::from_ref(team),
                );
            }
        }
        self.dispatch_event().await
    }

    fn remember_pull_request(&self, pull_request: &github::PullRequest) {
        self.people_cache.update(&self.repository, pull_request);
        self.requested_teams_cache.add(
            &self.repository,
            pull_request.number,
            pull_request.requested_teams.as_deref().unwrap_or_default(),
        );
    }

    // This defaults to using the github name if no slack name is configured, since this is not
    // used for actually sending messages, but just for referring to users in slack messages.
    fn slack_user_name(&self, user: &github::User) -> String {
        match self.config.users().slack_user_name(user.login()) {
            Some(slack_user) => slack_user,
            None => user.login().to_string(),
        }
    }

    fn slack_user_names(&self, users: &[github::User]) -> Vec<String> {
        users.iter().map(|u| self.slack_user_name(u)).collect()
    }

    async fn pull_request_commits(
        &self,
        pull_request: &github::PullRequest,
    ) -> Vec<github::Commit> {
        let cached = self.commits_cache.get(pull_request);
        self.count_cache_lookup("commits", cached.is_some());
        if let Some(commits) = cached {
            return commits;
        }

        match self
            .github_session
            .get_pull_request_commits(
                self.repository.owner.login(),
                &self.repository.name,
                pull_request.number,
            )
            .await
        {
            Ok(commits) => {
                self.commits_cache.insert(pull_request, commits.clone());
                commits
            }
            Err(e) => {
                error!("Error looking up PR commits: {}", e);
                vec![]
            }
        }
    }

    // A failed lookup notifies without past reviewers rather than dropping the event.
    async fn reviewed(&self, pull_request: &github::PullRequest) -> github::ReviewedPullRequest {
        let cached = self
            .reviewers_cache
            .get(&self.repository, pull_request.number);
        self.count_cache_lookup("reviewers", cached.is_some());
        if let Some(reviewers) = cached {
            return github::ReviewedPullRequest::new(pull_request.clone(), reviewers);
        }

        let reviewers = match self
            .github_session
            .get_pull_request_reviews(
                self.repository.owner.login(),
                &self.repository.name,
                pull_request.number,
            )
            .await
        {
            Ok(reviews) => self.reviewers_cache.insert_looked_up(
                &self.repository,
                pull_request.number,
                reviews.into_iter().map(|r| r.user).collect(),
            ),
            Err(e) => {
                error!("Error looking up PR reviewers: {}", e);
                self.metrics.github_reviewer_lookup_failures.inc();
                vec![]
            }
        };
        github::ReviewedPullRequest::new(pull_request.clone(), reviewers)
    }

    fn count_cache_lookup(&self, cache: &str, hit: bool) {
        let result = if hit { "hit" } else { "miss" };
        self.metrics
            .github_cache_lookups
            .with_label_values(&[cache, result])
            .inc();
    }

    /// Publishes a hint to the PR's participants without messaging anyone.
    async fn publish_hint(
        &self,
        pull_request: &dyn github::Notifiable,
        pr_commits: &[github::Commit],
    ) {
        let mut participants = self.all_participants(pull_request, pr_commits).await;
        // The PR no longer lists a reviewer whose request was just removed.
        if let Some(ref reviewer) = self.data.requested_reviewer {
            participants.add_user(reviewer.clone());
        }
        self.messenger.publish_to_all(
            &self.data.sender,
            &self.repository,
            &participants,
            &[self.build_thread(pull_request)],
        );
    }

    async fn all_participants(
        &self,
        pull_request: &dyn github::Notifiable,
        pr_commits: &[github::Commit],
    ) -> Participants {
        // Issues do not have a repo and cannot have teams assigned
        let Some(repo) = pull_request.repo() else {
            return participants_of(
                pull_request.user(),
                pull_request.assignees_and_reviewers(),
                vec![],
                pr_commits,
            );
        };
        let current = pull_request.teams();
        let teams = self.team_participants(repo, current.clone()).await;
        let mut participants = participants_of(
            pull_request.user(),
            pull_request.assignees_and_reviewers(),
            teams,
            pr_commits,
        );
        self.add_past_team_hints(&mut participants, repo, pull_request.number(), &current)
            .await;
        participants
    }

    async fn add_past_team_hints(
        &self,
        participants: &mut Participants,
        repo: &github::Repo,
        number: u32,
        current: &[github::Team],
    ) {
        let past = self
            .requested_teams_cache
            .get(repo, number)
            .into_iter()
            .filter(|t| !current.iter().any(|c| c.id == t.id))
            .collect();
        for (_, members) in self.team_participants(repo, past).await {
            for user in &members {
                participants.add_hint_recipient(user);
            }
        }
    }

    async fn team_participants(
        &self,
        repo: &github::Repo,
        teams: Vec<github::Team>,
    ) -> Vec<(String, Vec<github::User>)> {
        let mut participants = vec![];

        for t in teams {
            let team = format!("{}/{}", repo.owner.login(), t.slug).to_lowercase();
            let team_members = self.team_members_cache.get(repo, t.id);
            if let Some(team_members) = team_members {
                participants.push((team, team_members));
            } else {
                let team_members = self.github_session.get_team_members(repo, t.id).await;
                match team_members {
                    Ok(m) => {
                        participants.push((team, m.clone()));
                        self.team_members_cache.insert(repo, t.id, m);
                    }
                    Err(e) => {
                        error!("Error getting team members: {}", e);
                    }
                }
            }
        }

        participants
    }

    fn reviewer_names(&self, pull_request: &github::PullRequest) -> Vec<String> {
        let mut reviewer_names = vec![];

        if let Some(ref reviewers) = pull_request.requested_reviewers {
            reviewer_names.extend(self.slack_user_names(reviewers));
        }
        if let Some(ref teams) = pull_request.requested_teams {
            reviewer_names.extend(teams.iter().map(|t| format!("@{}", t.slug)));
        }

        reviewer_names
    }

    async fn handle_ping(&self) -> EventResponse {
        (StatusCode::OK, "ping".into())
    }

    async fn handle_pr(&self) -> EventResponse {
        enum NotifyMode {
            All,
            Channel,
            Hint,
            None,
        }

        if let Some(ref pull_request) = self.data.pull_request {
            let verb: Option<String>;
            let notify_mode;
            if self.action == "opened" {
                verb = Some(format!(
                    "opened by {}",
                    self.slack_user_name(&pull_request.user)
                ));
                notify_mode = NotifyMode::Channel;
            } else if self.action == "closed" {
                if pull_request.merged == Some(true) {
                    verb = Some("merged".to_string());
                } else {
                    verb = Some("closed".to_string());
                }
                notify_mode = NotifyMode::All;
            } else if self.action == "reopened" {
                verb = Some("reopened".to_string());
                notify_mode = NotifyMode::Channel;
            } else if self.action == "edited" {
                verb = Some("edited".to_string());
                notify_mode = NotifyMode::Hint;
            } else if self.action == "ready_for_review" {
                verb = Some("is ready for review".to_string());
                notify_mode = NotifyMode::All;
            } else if self.action == "converted_to_draft" {
                verb = Some("converted to draft".to_string());
                notify_mode = NotifyMode::Hint;
            } else if self.action == "assigned" {
                let assignees_str = self.slack_user_names(&pull_request.assignees).join(", ");
                verb = Some(format!("assigned to {}", assignees_str));
                notify_mode = NotifyMode::All;
            } else if self.action == "unassigned" {
                verb = Some("unassigned".to_string());
                notify_mode = NotifyMode::Channel;
            } else if self.action == "review_requested" {
                let mut reviewers_str = self.reviewer_names(pull_request).join(", ");
                if reviewers_str.is_empty() {
                    reviewers_str = "<nobody>".into();
                }
                verb = Some(format!(
                    "by {} submitted for review to {}",
                    self.slack_user_name(&pull_request.user),
                    reviewers_str
                ));

                notify_mode = NotifyMode::All;
            } else if self.action == "synchronize" {
                verb = Some("synchronize".to_string());
                // The push event publishes the hint.
                notify_mode = NotifyMode::None;
            } else {
                verb = None;
                notify_mode = NotifyMode::Hint;
            }

            let notify_mode = match notify_mode {
                NotifyMode::All | NotifyMode::Channel if pull_request.is_draft() => {
                    NotifyMode::Hint
                }
                mode => mode,
            };

            let commits = self.pull_request_commits(pull_request).await;

            // `send_to_all` publishes its own hint.
            if matches!(notify_mode, NotifyMode::Channel | NotifyMode::Hint) {
                let reviewed = &self.reviewed(pull_request).await;
                self.publish_hint(&reviewed, &commits).await;
            }

            if let Some(ref verb) = verb {
                let branch_name = &pull_request.base.ref_name;

                let attachments = vec![
                    SlackAttachmentBuilder::new("")
                        .title(format!(
                            "Pull Request #{}: \"{}\"",
                            pull_request.number,
                            pull_request.title.as_str()
                        ))
                        .title_link(pull_request.html_url.as_str())
                        .build(),
                ];

                let msg = format!("Pull Request {}", verb);
                let thread = self.build_thread(&pull_request);
                match notify_mode {
                    NotifyMode::Channel => self.messenger.send_to_channel(
                        &msg,
                        &attachments,
                        &self.repository,
                        branch_name,
                        &commits,
                        vec![thread],
                        self.action == "opened",
                    ),

                    NotifyMode::All => {
                        let reviewed = &self.reviewed(pull_request).await;
                        self.messenger.send_to_all(
                            &msg,
                            &attachments,
                            &pull_request.user,
                            &self.data.sender,
                            &self.repository,
                            self.all_participants(&reviewed, &commits).await,
                            branch_name,
                            &commits,
                            vec![thread],
                        )
                    }

                    NotifyMode::Hint | NotifyMode::None => (),
                };

                let jira_projects = self
                    .config
                    .repos()
                    .jira_projects(&self.repository, branch_name);

                let is_pull_request_first_ready =
                    self.action == "opened" || self.action == "ready_for_review";

                // Mark JIRAs in review for PR open
                if is_pull_request_first_ready {
                    if let Some(ref jira_config) = self.config.jira {
                        if let Some(ref jira_session) = self.jira_session {
                            if commits.len() > MAX_COMMITS_FOR_JIRA_CONSIDERATION {
                                let msg = format!(
                                    "Too many commits on Pull Request #{}. Ignoring JIRAs.",
                                    pull_request.number
                                );
                                self.messenger.send_to_owner(
                                    &msg,
                                    &attachments,
                                    &pull_request.user,
                                    &self.repository,
                                    branch_name,
                                    &commits,
                                );
                            } else {
                                jira::workflow::submit_for_review(
                                    pull_request,
                                    &commits,
                                    &jira_projects,
                                    jira_session.deref(),
                                    jira_config,
                                )
                                .await;
                            }
                        }
                    }
                }

                // Check for jira reference on ready for review and PR title rename
                // (since JIRA check ignore is based on PR title)
                if is_pull_request_first_ready
                    || self.action == "edited"
                    || self.action == "synchronize"
                {
                    // Mark if no JIRA references
                    jira::check_jira_refs(
                        pull_request,
                        &commits,
                        &jira_projects,
                        self.github_session.deref(),
                    )
                    .await;
                }
            }

            let release_branch_prefix = self.config.repos().release_branch_prefix(&self.repository);
            if self.action == "labeled" {
                if let Some(ref label) = self.data.label {
                    self.merge_pull_request(pull_request, label, &release_branch_prefix, &commits);
                }
            } else if verb == Some("merged".to_string()) {
                self.merge_pull_request_all_labels(pull_request, &release_branch_prefix, &commits)
                    .await;
            }
        }

        (StatusCode::OK, "pr".into())
    }

    async fn handle_pr_review_comment(&self) -> EventResponse {
        if let Some(ref pull_request) = self.data.pull_request {
            if let Some(ref comment) = self.data.comment {
                if self.action == "created" {
                    if self.is_ignored_comment(&comment) {
                        return (StatusCode::OK, "pr_review_comment".into());
                    }
                    let pull_request = &self.reviewed(pull_request).await;
                    let branch_name = &pull_request.base.ref_name;
                    let commits = self.pull_request_commits(pull_request).await;

                    let review = comment.pull_request_review_id.map(|id| {
                        let text = github_markdown::visible_text(comment.body());
                        let grouped = SlackAttachmentBuilder::new(&text)
                            .title(comment.path.clone().unwrap_or_default())
                            .title_link(comment.html_url.as_str())
                            .build();
                        ReviewItem::comment(
                            id,
                            comment.id,
                            &self.review_msg(pull_request, &comment.user),
                            grouped,
                        )
                    });

                    self.do_pull_request_comment(
                        &pull_request,
                        &comment,
                        branch_name,
                        &commits,
                        review,
                    )
                    .await;
                }
            }
        }

        (StatusCode::OK, "pr_review_comment".into())
    }

    async fn handle_pr_review(&self) -> EventResponse {
        if let Some(ref pull_request) = self.data.pull_request {
            if let Some(ref review) = self.data.review {
                self.reviewers_cache
                    .add(&self.repository, pull_request.number, &review.user);

                if self.action == "submitted" {
                    let review_msg = self.review_msg(pull_request, &review.user);

                    // just a comment. should just be handled by regular comment handler.
                    if review.state == "commented" {
                        if self.is_ignored_comment(&review) {
                            return (StatusCode::OK, "pr_review [comment]".into());
                        }
                        let pull_request = &self.reviewed(pull_request).await;
                        let commits = self.pull_request_commits(pull_request).await;
                        self.do_pull_request_comment(
                            &pull_request,
                            &review,
                            &pull_request.base.ref_name,
                            &commits,
                            Some(ReviewItem::commented(review.id, &review_msg)),
                        )
                        .await;
                        return (StatusCode::OK, "pr_review [comment]".into());
                    }

                    let action_msg;
                    let state_msg;
                    let color;
                    if review.state == "changes_requested" {
                        action_msg = "requested changes to";
                        state_msg = "Changes Requested";
                        color = "danger";
                    } else if review.state == "approved" {
                        action_msg = "approved";
                        state_msg = "Approved";
                        color = "good";
                    } else {
                        let reviewed = &self.reviewed(pull_request).await;
                        let commits = self.pull_request_commits(pull_request).await;
                        self.publish_hint(&reviewed, &commits).await;
                        return (StatusCode::OK, "pr_review [ignored]".into());
                    }

                    let pull_request = &self.reviewed(pull_request).await;
                    let branch_name = &pull_request.base.ref_name;
                    let commits = self.pull_request_commits(pull_request).await;

                    let msg = format!(
                        "{} {} PR \"{}\"",
                        self.slack_user_name(&review.user),
                        action_msg,
                        util::make_link(
                            pull_request.html_url.as_str(),
                            pull_request.title.as_str(),
                        )
                    );

                    let attachments = vec![
                        SlackAttachmentBuilder::new(&github_markdown::visible_text(review.body()))
                            .title(format!("Review: {}", state_msg))
                            .title_link(review.html_url.as_str())
                            .color(color)
                            .build(),
                    ];

                    let mut participants = self.all_participants(&pull_request, &commits).await;
                    for username in util::get_mentioned_usernames(review.body()) {
                        participants.add_user(github::User::new(username));
                    }

                    self.messenger.send_review_to_all(
                        Some(&ReviewItem::submitted(review.id, &review_msg)),
                        &msg,
                        &attachments,
                        &pull_request.user,
                        &self.data.sender,
                        &self.repository,
                        participants,
                        branch_name,
                        &commits,
                        vec![self.build_thread(&pull_request)],
                    );
                } else {
                    let reviewed = &self.reviewed(pull_request).await;
                    let commits = self.pull_request_commits(pull_request).await;
                    self.publish_hint(&reviewed, &commits).await;
                }
            }
        }

        (StatusCode::OK, "pr_review".into())
    }

    fn is_ignored_comment(&self, comment: &dyn github::CommentLike) -> bool {
        if github_markdown::visible_text(comment.body()).is_empty() {
            return true;
        }

        if comment.user().login() == self.github_session.bot_name()
            || self
                .config
                .slack
                .ignored_users
                .contains(&comment.user().login().to_string())
        {
            info!(
                "Ignoring message from bot ({}): {}",
                comment.user().login(),
                comment.body()
            );
            return true;
        }

        false
    }

    async fn do_pull_request_comment(
        &self,
        pull_request: &dyn github::Notifiable,
        comment: &dyn github::CommentLike,
        branch_name: &str,
        commits: &[github::Commit],
        review: Option<ReviewItem>,
    ) {
        let msg = format!(
            "Comment on \"{}\"",
            util::make_link(pull_request.html_url(), pull_request.title())
        );

        let attachments = vec![
            SlackAttachmentBuilder::new(&github_markdown::visible_text(comment.body()))
                .title(format!("{} said:", self.slack_user_name(comment.user())))
                .title_link(comment.html_url())
                .build(),
        ];

        let mut participants = self.all_participants(pull_request, commits).await;
        for username in util::get_mentioned_usernames(comment.body()) {
            participants.add_user(github::User::new(username));
        }

        self.messenger.send_review_to_all(
            review.as_ref(),
            &msg,
            &attachments,
            pull_request.user(),
            &self.data.sender,
            &self.repository,
            participants,
            branch_name,
            commits,
            vec![self.build_thread(pull_request)],
        );
    }

    fn review_msg(&self, pull_request: &github::PullRequest, reviewer: &github::User) -> String {
        format!(
            "{} reviewed PR \"{}\"",
            self.slack_user_name(reviewer),
            util::make_link(pull_request.html_url.as_str(), pull_request.title.as_str())
        )
    }

    async fn handle_commit_comment(&self) -> EventResponse {
        if let Some(ref comment) = self.data.comment {
            if self.action == "created" {
                if let Some(ref commit_id) = comment.commit_id {
                    let text = github_markdown::visible_text(comment.body());
                    if text.is_empty() {
                        return (StatusCode::OK, "commit_comment".into());
                    }

                    let commit: &str = &commit_id[0..7];
                    let commit_url = format!("{}/commit/{}", self.repository.html_url, commit_id);
                    let commit_path = if let Some(ref path) = comment.path {
                        path.to_string()
                    } else {
                        commit.to_string()
                    };

                    let msg = format!(
                        "Comment on \"{}\" ({})",
                        commit_path,
                        util::make_link(commit_url.as_str(), commit)
                    );

                    let attachments = vec![
                        SlackAttachmentBuilder::new(&text)
                            .title(format!("{} said:", self.slack_user_name(&comment.user)))
                            .title_link(comment.html_url.as_str())
                            .build(),
                    ];

                    // TODO: should try to tie this back to a PR to get this to the right channel.
                    let branch_name = "";
                    let commits = Vec::<github::Commit>::new();

                    let commit_prs = match self
                        .github_session
                        .get_pull_requests_by_commit(
                            self.repository.owner.login(),
                            &self.repository.name,
                            commit,
                            None,
                        )
                        .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            error!(
                                "Error looking up PR for '{}' ({}): {}",
                                branch_name,
                                self.data.after(),
                                e
                            );
                            return (StatusCode::OK, "push [no PR]".into());
                        }
                    };
                    let threads = commit_prs.iter().map(|pr| self.build_thread(&pr)).collect();
                    self.messenger.send_to_all(
                        &msg,
                        &attachments,
                        &comment.user,
                        &self.data.sender,
                        &self.repository,
                        Participants::new(),
                        branch_name,
                        &commits,
                        threads,
                    );
                }
            }
        }

        (StatusCode::OK, "commit_comment".into())
    }

    // None for a plain issue, and also when the PR lookup fails, so the comment
    // still notifies as an issue.
    async fn issue_pull_request(&self, issue: &github::Issue) -> Option<github::PullRequest> {
        if !issue.html_url.contains("/pull/") {
            return None;
        }
        match self
            .github_session
            .get_pull_request(
                self.repository.owner.login(),
                &self.repository.name,
                issue.number,
            )
            .await
        {
            Ok(pr) => {
                self.remember_pull_request(&pr);
                Some(pr)
            }
            Err(e) => {
                error!(
                    "Error refetching issue #{} as pull request: {}",
                    issue.number, e
                );
                None
            }
        }
    }

    async fn handle_issue_comment(&self) -> EventResponse {
        if let (Some(comment), Some(issue)) = (&self.data.comment, &self.data.issue) {
            if self.action == "created" {
                if self.is_ignored_comment(&comment) {
                    return (StatusCode::OK, "issue_comment".into());
                }

                // GitHub sends PR comments as issue comments; only the PR has a branch,
                // commits and reviewers.
                if let Some(pr) = self.issue_pull_request(issue).await {
                    let pr = &self.reviewed(&pr).await;
                    let commits = self.pull_request_commits(pr).await;

                    self.do_pull_request_comment(&pr, &comment, &pr.base.ref_name, &commits, None)
                        .await;
                } else {
                    // issues do not have branches or commits -> main channel is fine.
                    self.do_pull_request_comment(&issue, &comment, "", &[], None)
                        .await;
                }
            }
        }
        (StatusCode::OK, "issue_comment".into())
    }

    async fn handle_push(&self) -> EventResponse {
        if self.data.deleted() || self.data.created() {
            // ignore
            return (StatusCode::OK, "push [ignored]".into());
        }

        if !self.data.ref_name().is_empty()
            && !self.data.after().is_empty()
            && !self.data.before().is_empty()
        {
            let ref_name = self.data.ref_name();
            let branch_name = ref_name
                .strip_prefix("refs/heads/")
                .unwrap_or(ref_name)
                .to_string();

            let release_branch_prefix = self.config.repos().release_branch_prefix(&self.repository);
            let is_versioned_branch = github::is_main_branch(&branch_name)
                || branch_name.starts_with(&release_branch_prefix);

            // only lookup PRs for non-main branches
            if !is_versioned_branch {
                let prs = match self
                    .github_session
                    .get_pull_requests(
                        self.repository.owner.login(),
                        &self.repository.name,
                        Some("open"),
                        Some(&branch_name),
                    )
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        error!(
                            "Error looking up PR for '{}' ({}): {}",
                            branch_name,
                            self.data.after(),
                            e
                        );
                        return (StatusCode::OK, "push [no PR]".into());
                    }
                };

                // there appears to be a race condition in github where the get PR's call may not
                // yet return the new hash, so check both.
                let prs: Vec<github::PullRequest> = prs
                    .into_iter()
                    .filter(|pr| {
                        pr.head.sha == self.data.before() || pr.head.sha == self.data.after()
                    })
                    // The push sets the head; commits cached for the old head are stale.
                    .map(|mut pr| {
                        pr.head.sha = self.data.after().to_string();
                        pr
                    })
                    .collect();

                if prs.is_empty() {
                    info!("No PRs found for '{}' ({})", branch_name, self.data.after());
                } else {
                    let attachments: Vec<_> = if let Some(ref commits) = self.data.commits {
                        commits
                            .iter()
                            .map(|commit| {
                                let msg = commit.message.lines().next().unwrap_or("");
                                let hash: &str = &commit.id[0..7];
                                let attach =
                                    format!("{}: {}", util::make_link(&commit.url, hash), msg);
                                SlackAttachmentBuilder::new(&attach).build()
                            })
                            .collect()
                    } else {
                        vec![]
                    };

                    let message = format!(
                        "{} pushed {} commit(s) to branch {}",
                        self.slack_user_name(&self.data.sender),
                        attachments.len(),
                        branch_name
                    );

                    for pull_request in &prs {
                        self.remember_pull_request(pull_request);
                        let commits = self.pull_request_commits(pull_request).await;
                        let reviewed = &self.reviewed(pull_request).await;

                        if pull_request.is_draft() {
                            info!("Skipping WIP PR #{}", pull_request.number);
                            self.publish_hint(&reviewed, &commits).await;
                            continue;
                        }

                        let mut attachments = attachments.clone();
                        attachments.insert(
                            0,
                            SlackAttachmentBuilder::new("")
                                .title(format!(
                                    "Pull Request #{}: \"{}\"",
                                    pull_request.number,
                                    pull_request.title.as_str()
                                ))
                                .title_link(pull_request.html_url.as_str())
                                .build(),
                        );

                        self.messenger.send_to_all(
                            &message,
                            &attachments,
                            &pull_request.user,
                            &self.data.sender,
                            &self.repository,
                            self.all_participants(&reviewed, &commits).await,
                            &branch_name,
                            &commits,
                            vec![self.build_thread(&pull_request)],
                        );

                        if self.data.forced()
                            && self.config.repos().notify_force_push(&self.repository)
                        {
                            let msg = force_push::req(
                                &self.repository,
                                pull_request,
                                self.data.before(),
                                self.data.after(),
                            );
                            self.force_push.send(msg);
                        }

                        // Lookup jira projects for this PR's base branch
                        let jira_projects = self
                            .config
                            .repos()
                            .jira_projects(&self.repository, &pull_request.base.ref_name);

                        // Mark if no JIRA references
                        jira::check_jira_refs(
                            pull_request,
                            &commits,
                            &jira_projects,
                            self.github_session.deref(),
                        )
                        .await;
                    }
                }
            }

            // Note: check for jira projects on the branch being pushed to
            let has_jira_projects = !self
                .config
                .repos()
                .jira_projects(&self.repository, &branch_name)
                .is_empty();

            // Mark JIRAs as merged
            if is_versioned_branch && has_jira_projects {
                if let Some(ref commits) = self.data.commits {
                    let msg = repo_version::req(
                        &self.repository,
                        &branch_name,
                        self.data.after(),
                        commits,
                    );
                    self.repo_version.send(msg);
                }
            }
        }

        (StatusCode::OK, "push".into())
    }

    async fn handle_check_suite(&self) -> EventResponse {
        match self.data.check_suite {
            Some(ref suite) => {
                self.publish_check(suite).await;
                (StatusCode::OK, "check_suite".into())
            }
            _ => (StatusCode::OK, "check_suite [ignored]".into()),
        }
    }

    // Every job reports a check run, so only failures get hints; their suite reports the rest
    // when it completes.
    async fn handle_check_run(&self) -> EventResponse {
        match self.data.check_run {
            Some(ref run) if self.action == "completed" && run.failed() => {
                self.publish_check(run).await;
                (StatusCode::OK, "check_run".into())
            }
            _ => (StatusCode::OK, "check_run [ignored]".into()),
        }
    }

    // Checks message nobody in Slack.
    async fn publish_check(&self, check: &github::CheckHook) {
        for pr in &check.pull_requests {
            if pr.base.repo.id != self.repository.id {
                info!(
                    "Skipping PR #{} for check: it is in another repository",
                    pr.number
                );
                continue;
            }

            if let Some(participants) = self.cached_participants(pr).await {
                let guid = format!(
                    "{}/{}/{}",
                    self.repository.owner.login(),
                    self.repository.name,
                    pr.number
                );
                // Hints read only the thread's number.
                let thread = messenger::Thread::for_issue(&guid, pr.number as u64);
                self.messenger.publish_to_all(
                    &self.data.sender,
                    &self.repository,
                    &participants,
                    &[thread],
                );
                continue;
            }

            let pull_request = match self
                .github_session
                .get_pull_request(
                    self.repository.owner.login(),
                    &self.repository.name,
                    pr.number,
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    error!("Error looking up PR #{} for check: {}", pr.number, e);
                    continue;
                }
            };
            self.remember_pull_request(&pull_request);

            let reviewed = &self.reviewed(&pull_request).await;
            let commits = self.pull_request_commits(reviewed).await;
            self.publish_hint(&reviewed, &commits).await;
        }
    }

    // Checks name their PRs without carrying them. With the PR's people, reviewers and
    // commits all cached, a check costs no API calls.
    async fn cached_participants(&self, pr: &github::CheckPullRequest) -> Option<Participants> {
        let people = self.people_cache.get(&self.repository, pr.number);
        self.count_cache_lookup("people", people.is_some());
        let people = people?;
        // Counted only on a full hit: otherwise the fallback reads them again and counts that.
        let reviewers = self.reviewers_cache.get(&self.repository, pr.number);
        let commits = self.commits_cache.get_for_check(&self.repository, pr);
        let (Some(reviewers), Some(commits)) = (reviewers, commits) else {
            return None;
        };
        self.count_cache_lookup("reviewers", true);
        self.count_cache_lookup("commits", true);

        let mut assignees_and_reviewers = people.assignees;
        assignees_and_reviewers.extend(people.requested_reviewers);
        assignees_and_reviewers.extend(reviewers);
        let teams = self
            .team_participants(&self.repository, people.requested_teams.clone())
            .await;
        let mut participants =
            participants_of(&people.author, assignees_and_reviewers, teams, &commits);
        self.add_past_team_hints(
            &mut participants,
            &self.repository,
            pr.number,
            &people.requested_teams,
        )
        .await;
        Some(participants)
    }

    async fn merge_pull_request_all_labels(
        &self,
        pull_request: &github::PullRequest,
        release_branch_prefix: &str,
        commits: &[github::Commit],
    ) {
        if !pull_request.is_merged() {
            return;
        }

        let branch_name = &pull_request.base.ref_name;

        let labels = match self
            .github_session
            .get_pull_request_labels(
                self.repository.owner.login(),
                &self.repository.name,
                pull_request.number,
            )
            .await
        {
            Ok(l) => l,
            Err(e) => {
                self.messenger.send_to_owner(
                    "Error getting Pull Request labels",
                    &[SlackAttachmentBuilder::new(&format!("{}", e))
                        .color("danger")
                        .build()],
                    &pull_request.user,
                    &self.repository,
                    branch_name,
                    commits,
                );
                return;
            }
        };

        for label in &labels {
            self.merge_pull_request(pull_request, label, release_branch_prefix, commits);
        }
    }

    fn merge_pull_request(
        &self,
        pull_request: &github::PullRequest,
        label: &github::Label,
        release_branch_prefix: &str,
        commits: &[github::Commit],
    ) {
        if !pull_request.is_merged() {
            return;
        }

        let backport = match pr_merge::backport_label_target(&label.name) {
            Some(b) => b,
            None => return,
        };
        let target_branch = if github::is_main_branch(&backport) {
            backport
        } else {
            release_branch_prefix.to_string() + &backport
        };

        let req = pr_merge::req(
            &self.repository,
            pull_request,
            &target_branch,
            release_branch_prefix,
            commits,
        );
        self.pr_merge.send(req);
    }

    fn build_thread(&self, pull_request: &dyn github::PullRequestLike) -> messenger::Thread {
        let guid = format!(
            "{}/{}/{}",
            self.repository.owner.login(),
            self.repository.name,
            pull_request.number()
        );
        // Issues share the comment path; only real pull requests get a root message.
        let number = pull_request.number() as u64;
        if !pull_request.has_commits() {
            return messenger::Thread::for_issue(&guid, number);
        }

        let subject = format!(
            "Pull Request #{}: \"{}\"",
            pull_request.number(),
            pull_request.title()
        );
        let attachment = SlackAttachmentBuilder::new("")
            .title(subject.clone())
            .title_link(pull_request.html_url())
            .build();

        messenger::Thread::for_pull_request(&guid, number, &subject, attachment)
    }
}

fn participants_of(
    author: &github::User,
    assignees_and_reviewers: Vec<github::User>,
    teams: Vec<(String, Vec<github::User>)>,
    commits: &[github::Commit],
) -> Participants {
    let mut participants = Participants::new();
    for u in assignees_and_reviewers {
        participants.add_user(u);
    }
    participants.add_user(author.clone());
    for (team, members) in teams {
        for u in members {
            participants.add_team_member(u, &team);
        }
    }
    for commit in commits {
        if let Some(ref author) = commit.author {
            participants.add_user(author.clone());
        }
    }
    participants
}
