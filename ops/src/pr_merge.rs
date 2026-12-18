use std::borrow::Borrow;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use conventional::{Commit, Simple as _};
use log::{error, info};
use regex::Regex;

use crate::git::Git;
use crate::git_clone_manager::GitCloneManager;
use crate::messenger;
use crate::slack::{SlackAttachmentBuilder, SlackRequest};
use crate::worker;
use octobot_lib::config::Config;
use octobot_lib::errors::*;
use octobot_lib::github;
use octobot_lib::github::api::{GithubSessionFactory, Session};
use octobot_lib::metrics::{self, Metrics};

const FAILED_BACKPORT_LABEL: &str = "failed-backport";

/// Returns the branch suffix named by a backport label (e.g. "1.0" for
/// "backport-1.0"), or None if the label is not a backport label.
pub fn backport_label_target(label: &str) -> Option<String> {
    let re = Regex::new(r"(?i)^backport-(.+)").unwrap();
    re.captures(label).map(|c| c[1].to_string())
}

/// Labels on the source PR that should be copied to its backport PRs:
/// everything except the labels that drive the backport bot itself.
fn labels_to_propagate(pull_request: &github::PullRequest) -> Vec<String> {
    pull_request
        .labels
        .iter()
        .flatten()
        .map(|l| l.name.clone())
        .filter(|name| {
            backport_label_target(name).is_none()
                && !name.eq_ignore_ascii_case(FAILED_BACKPORT_LABEL)
        })
        .collect()
}

/// Names the branch for backporting `head_branch` to `target_branch`
/// from the last path segment of each.
fn backport_branch_name(
    head_branch: &str,
    target_branch: &str,
    release_branch_prefix: &str,
) -> String {
    let last_segment = |branch: &str| branch.rsplit('/').next().unwrap_or(branch).to_string();
    let name = format!(
        "{}-{}",
        last_segment(head_branch),
        last_segment(target_branch)
    );
    // Repos treat branches with this prefix as releases (and may publish
    // them), so a backport branch must never carry it.
    if name.starts_with(release_branch_prefix) {
        format!("backport-{}", name)
    } else {
        name
    }
}

async fn clone_and_merge_pull_request<'a>(
    github_app: &'a dyn GithubSessionFactory,
    clone_mgr: &'a GitCloneManager,
    req: &'a PRMergeRequest,
    config: Arc<Config>,
    slack: Arc<dyn worker::Worker<SlackRequest>>,
) -> Result<()> {
    let owner = &req.repo.owner.login();
    let repo = &req.repo.name;

    let session = github_app
        .new_session(owner, repo)
        .await
        .context("getting new session")?;
    let held_clone_dir = clone_mgr.clone(owner, repo).await.context("cloning repo")?;
    let clone_dir = held_clone_dir.dir();
    let git = Git::new(session.github_host(), session.github_token(), clone_dir);

    merge_pull_request(&git, &session, req, config, slack).await
}

/// Fails if the backport does, after telling its owner.
pub async fn merge_pull_request<'a>(
    git: &'a Git,
    session: &'a dyn Session,
    req: &'a PRMergeRequest,
    config: Arc<Config>,
    slack: Arc<dyn worker::Worker<SlackRequest>>,
) -> Result<()> {
    if let Err(e) = try_merge_pull_request(git, session, req).await {
        let msg = format!(
            "Error backporting PR from {} to {}",
            req.pull_request.head.ref_name, req.target_branch
        );

        let github_markdown = format!(
            "{}\n<details>\n<summary>Details</summary>\n\n```\n{}\n```\n</details>",
            msg, e
        );
        let slack_markdown = format!("{}\n\n```\n{}\n```", msg, e);

        let attach = SlackAttachmentBuilder::new("")
            .markdown(&slack_markdown)
            .title(
                format!(
                    "Source PR: #{}: \"{}\"",
                    req.pull_request.number, req.pull_request.title
                )
                .as_str(),
            )
            .title_link(req.pull_request.html_url.clone())
            .color("danger")
            .build();

        let messenger = messenger::new(config.clone(), slack.clone());
        messenger.send_to_owner(
            &msg,
            &[attach],
            &req.pull_request.user,
            &req.repo,
            &req.target_branch,
            &req.commits,
        );

        if let Err(e) = session
            .comment_pull_request(
                req.repo.owner.login(),
                &req.repo.name,
                req.pull_request.number,
                &github_markdown,
            )
            .await
        {
            error!(
                "Error making backport failure comment on pull request: {}",
                e
            );
        }

        if let Err(e) = session
            .add_pull_request_labels(
                req.repo.owner.login(),
                &req.repo.name,
                req.pull_request.number,
                vec![FAILED_BACKPORT_LABEL.to_string()],
            )
            .await
        {
            error!("Error adding failed-backport label on pull request: {}", e);
        }
        return Err(e.context(msg));
    }
    Ok(())
}

pub async fn try_merge_pull_request(
    git: &Git,
    session: &dyn Session,
    req: &PRMergeRequest,
) -> Result<github::PullRequest> {
    let pull_request = &req.pull_request;
    if !pull_request.is_merged() {
        return Err(anyhow!(
            "Pull Request #{} is not yet merged.",
            pull_request.number
        ));
    }

    let merge_commit_sha = if let Some(ref sha) = pull_request.merge_commit_sha {
        sha
    } else {
        return Err(anyhow!(
            "Pull Request #{} has no merge commit.",
            pull_request.number
        ));
    };

    let pr_branch_name = backport_branch_name(
        &pull_request.head.ref_name,
        &req.target_branch,
        &req.release_branch_prefix,
    );

    // make sure there isn't already such a branch
    if git.has_remote_branch(&pr_branch_name)? {
        return Err(anyhow!(
            "PR branch already exists on origin: '{}'",
            pr_branch_name
        ));
    }

    let (title, body, whitespace_mode) = cherry_pick(
        git,
        merge_commit_sha,
        &pr_branch_name,
        pull_request.number,
        &req.target_branch,
        &pull_request.base.ref_name,
        &req.release_branch_prefix,
    )?;

    git.run(&["push", "origin", &format!("HEAD:{}", pr_branch_name)])?;

    let owner = &req.repo.owner.login();
    let repo = &req.repo.name;

    let new_pr = create_pr_with_retry(
        session,
        owner,
        repo,
        &title,
        &body,
        &pr_branch_name,
        &req.target_branch,
    )
    .await?;

    let mut assignees: Vec<String> = pull_request
        .assignees
        .iter()
        .filter(|a| !a.is_bot())
        .map(|a| a.login().to_string())
        .collect();

    // For new PRs, visibility for the original author suffers because
    // the original author is not a reviewer nor attached to the new PR
    // in any way.  To raise the visibility, add the original PR author
    // to the list of assignees
    if !pull_request.user.login().is_empty()
        && !pull_request.user.is_bot()
        && !assignees.contains(&pull_request.user.login().to_string())
    {
        assignees.push(pull_request.user.login().to_string());
    }

    // Errors past this point must not fail the backport: the backport PR has
    // already been created, so returning Err here would cause a misleading
    // "failed backport" comment to be posted on the original PR. Instead,
    // collect what failed and post a single comment on the backport PR so
    // the owner knows to finish those steps by hand.
    let mut manual_steps: Vec<String> = Vec::new();

    // The merged PR's past reviewers come only from a reviews lookup.
    let reviewed = match retry_once("get_pull_request_reviews", || {
        session.get_pull_request_reviews(owner, repo, pull_request.number)
    })
    .await
    {
        Ok(reviews) => github::ReviewedPullRequest::new(
            pull_request.clone(),
            reviews.into_iter().map(|r| r.user).collect(),
        ),
        Err(e) => {
            error!(
                "Error looking up reviewers of PR #{}: {}",
                pull_request.number, e
            );
            manual_steps.push(format!(
                "Request review from the reviewers of #{}: `{}`",
                pull_request.number, e
            ));
            github::ReviewedPullRequest::new(pull_request.clone(), vec![])
        }
    };

    let mut reviewers: Vec<String> = reviewed
        .all_reviewers()
        .into_iter()
        .filter(|a| !a.is_bot())
        .map(|a| a.login().to_string())
        .collect();
    reviewers.retain(|r| r != pull_request.user.login());

    if !assignees.is_empty() {
        let res = retry_once("assign_pull_request", || {
            session.assign_pull_request(owner, repo, new_pr.number, assignees.clone())
        })
        .await;
        if let Err(e) = res {
            error!("Error assigning backport PR #{}: {}", new_pr.number, e);
            manual_steps.push(format!(
                "Assign {}: `{}`",
                assignees
                    .iter()
                    .map(|a| format!("@{}", a))
                    .collect::<Vec<_>>()
                    .join(", "),
                e
            ));
        }
    }

    if !reviewers.is_empty() {
        let res = retry_once("request_review", || {
            session.request_review(owner, repo, new_pr.number, reviewers.clone())
        })
        .await;
        if let Err(e) = res {
            error!(
                "Error requesting reviewers on backport PR #{}: {}",
                new_pr.number, e
            );
            manual_steps.push(format!(
                "Request review from {}: `{}`",
                reviewers
                    .iter()
                    .map(|r| format!("@{}", r))
                    .collect::<Vec<_>>()
                    .join(", "),
                e
            ));
        }
    }

    let labels = labels_to_propagate(pull_request);
    if !labels.is_empty() {
        let res = retry_once("add_pull_request_labels", || {
            session.add_pull_request_labels(owner, repo, new_pr.number, labels.clone())
        })
        .await;
        if let Err(e) = res {
            error!(
                "Error adding labels to backport PR #{}: {}",
                new_pr.number, e
            );
            manual_steps.push(format!(
                "Add labels {}: `{}`",
                labels
                    .iter()
                    .map(|l| format!("`{}`", l))
                    .collect::<Vec<_>>()
                    .join(", "),
                e
            ));
        }
    }

    if !manual_steps.is_empty() {
        let msg = format!(
            "Backport bot could not complete the following on this PR; please do them manually:\n\n- {}",
            manual_steps.join("\n- ")
        );
        if let Err(e) = session
            .comment_pull_request(owner, repo, new_pr.number, &msg)
            .await
        {
            error!(
                "Error commenting manual-steps notice on backport PR #{}: {}",
                new_pr.number, e
            );
        }
    }

    if !whitespace_mode.is_empty() {
        let msg = format!(
            "Cherry-pick required option `{}`. Please verify correctness.",
            whitespace_mode
        );
        if let Err(e) = session
            .comment_pull_request(owner, repo, new_pr.number, &msg)
            .await
        {
            error!("Error making whitespace comment on pull request: {}", e);
        }
    }

    Ok(new_pr)
}

pub fn cherry_pick(
    git: &Git,
    commit_hash: &str,
    pr_branch_name: &str,
    pr_number: u32,
    target_branch: &str,
    orig_base_branch: &str,
    release_branch_prefix: &str,
) -> Result<(String, String, String)> {
    git.checkout_branch(pr_branch_name, &format!("origin/{}", target_branch))?;

    let (user, email) = git.get_commit_author(commit_hash)?;
    let email = format!("user.email={}", email);
    let user = format!("user.name={}", user);
    let user_opts = ["-c", &email, "-c", &user];

    // cherry-pick!

    let mut whitespace_mode = "";
    if let Err(e) = do_cherry_pick(git, commit_hash, &[], &user_opts) {
        info!(
            "Could not cherry-pick normally. Ignoring changed whitespace. {}",
            e
        );

        whitespace_mode = "ignore-space-change";
        if let Err(e) = do_cherry_pick(git, commit_hash, &["-X", whitespace_mode], &user_opts) {
            info!(
                "Could not cherry-pick with `-X {}`. Ignoring all whitespace. {}",
                whitespace_mode, e
            );

            whitespace_mode = "ignore-all-space";
            if let Err(e) = do_cherry_pick(git, commit_hash, &["-X", whitespace_mode], &user_opts) {
                info!("Could not cherry-pick with `-X {}`: {}", whitespace_mode, e);
                return Err(e);
            }
        }
    }

    let desc = git.get_commit_desc(commit_hash)?;
    let (title, body) = make_merge_desc(
        desc,
        commit_hash,
        pr_number,
        target_branch,
        orig_base_branch,
        release_branch_prefix,
    );

    // change commit message
    let mut amend_args = vec![];
    amend_args.extend(user_opts.iter());
    amend_args.extend(["commit", "--amend", "-F", "-"].iter());
    git.run_with_stdin(&amend_args, &format!("{}\n\n{}", &title, &body))?;

    Ok((title, body, whitespace_mode.into()))
}

fn do_cherry_pick(
    git: &Git,
    commit_hash: &str,
    opts: &[&str],
    user_opts: &[&str],
) -> Result<String> {
    git.run(&["reset", "--hard"])?;

    let mut args = vec!["-c", "merge.renameLimit=999999"];
    args.extend(user_opts.iter());
    args.extend(["cherry-pick", "--allow-empty"].iter());
    args.extend(opts);
    args.push(commit_hash);

    git.run(&args)
}

fn make_merge_desc(
    orig_desc: (String, String),
    commit_hash: &str,
    pr_number: u32,
    target_branch: &str,
    orig_base_branch: &str,
    release_branch_prefix: &str,
) -> (String, String) {
    // grab original title and strip out the PR number at the end
    let pr_regex = Regex::new(r"(\s*\(#\d+\))+$").unwrap();
    let prev_merge_regex = Regex::new(r"^([^:]+->[^:]+: )+").unwrap();

    // strip out PR from title
    let orig_title = pr_regex.replace(&orig_desc.0, "");
    // strip out previous merge title prefixes
    let mut orig_title = prev_merge_regex.replace(&orig_title, "").into_owned();

    // strip out conventional commit prefix
    let mut prefix = String::new();
    if let Ok(commit) = Commit::new(&orig_title) {
        prefix = commit.type_().to_owned();
        if let Some(s) = commit.scope() {
            prefix += &format!("({})", s);
        }
        if commit.breaking() {
            prefix += "!";
        }
        prefix += ": ";
        orig_title = commit.description().to_owned();
    }

    // strip out 'release' from the prefix to keep titles shorter
    let mut target_branch = target_branch.to_owned();
    if target_branch.starts_with(release_branch_prefix) {
        target_branch = target_branch.replacen(release_branch_prefix, "", 1);
    }
    let mut orig_base_branch = orig_base_branch.to_owned();
    if orig_base_branch.starts_with(release_branch_prefix) {
        orig_base_branch = orig_base_branch.replacen(release_branch_prefix, "", 1);
    }

    let title = format!(
        "{}{}->{}: {}",
        prefix, orig_base_branch, target_branch, orig_title
    );
    let mut body = orig_desc.1;

    if !body.is_empty() {
        body += "\n\n";
    }
    body += format!("(cherry-picked from {}, PR #{})", commit_hash, pr_number).as_str();

    (title, body)
}

async fn retry_once<F, Fut, T>(label: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    match f().await {
        Ok(v) => Ok(v),
        Err(e) => {
            info!("retrying {label} after 1s due to error: {e}");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            f().await
        }
    }
}

async fn create_pr_with_retry(
    session: &dyn Session,
    owner: &str,
    repo: &str,
    title: &str,
    body: &str,
    pr_branch_name: &str,
    target_branch: &str,
) -> Result<github::PullRequest> {
    retry_once("create_pull_request", || {
        session.create_pull_request(owner, repo, title, body, pr_branch_name, target_branch)
    })
    .await
}

#[derive(Debug, PartialEq)]
pub struct PRMergeRequest {
    pub repo: github::Repo,
    pub pull_request: github::PullRequest,
    pub target_branch: String,
    pub release_branch_prefix: String,
    pub commits: Vec<github::Commit>,
}

struct Runner {
    config: Arc<Config>,
    github_app: Arc<dyn GithubSessionFactory>,
    clone_mgr: Arc<GitCloneManager>,
    slack: Arc<dyn worker::Worker<SlackRequest>>,
    metrics: Arc<Metrics>,
}

pub fn req(
    repo: &github::Repo,
    pull_request: &github::PullRequest,
    target_branch: &str,
    release_branch_prefix: &str,
    commits: &[github::Commit],
) -> PRMergeRequest {
    PRMergeRequest {
        repo: repo.clone(),
        pull_request: pull_request.clone(),
        target_branch: target_branch.to_string(),
        release_branch_prefix: release_branch_prefix.to_string(),
        commits: commits.into(),
    }
}

pub fn new_runner(
    config: Arc<Config>,
    github_app: Arc<dyn GithubSessionFactory>,
    clone_mgr: Arc<GitCloneManager>,
    slack: Arc<dyn worker::Worker<SlackRequest>>,
    metrics: Arc<Metrics>,
) -> Arc<dyn worker::Runner<PRMergeRequest>> {
    Arc::new(Runner {
        config,
        github_app,
        clone_mgr,
        slack,
        metrics,
    })
}

#[async_trait::async_trait]
impl worker::Runner<PRMergeRequest> for Runner {
    async fn handle(&self, req: PRMergeRequest) -> Result<()> {
        let _scoped_count = metrics::scoped_inc(&self.metrics.current_backport_count);
        let _scoped_timer = self.metrics.backport_duration.start_timer();

        clone_and_merge_pull_request(
            self.github_app.borrow(),
            self.clone_mgr.borrow(),
            &req,
            self.config.clone(),
            self.slack.clone(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backport_label_target() {
        assert_eq!(backport_label_target("backport-1.0"), Some("1.0".into()));
        assert_eq!(
            backport_label_target("Backport-master"),
            Some("master".into())
        );
        assert_eq!(backport_label_target("backport-"), None);
        assert_eq!(backport_label_target("failed-backport"), None);
        assert_eq!(backport_label_target("needs-backport-review"), None);
    }

    #[test]
    fn test_backport_branch_name() {
        assert_eq!(
            backport_branch_name("me/my-feature", "release/1.0", "release/"),
            "my-feature-1.0"
        );
        assert_eq!(
            backport_branch_name("my-feature", "release-1.0", "release-"),
            "my-feature-release-1.0"
        );
    }

    // A backport branch must not look like a release branch.
    #[test]
    fn test_backport_branch_name_avoids_release_prefix() {
        assert_eq!(
            backport_branch_name("me/perf-1/release-1.25", "release-1.23", "release-"),
            "backport-release-1.25-release-1.23"
        );
        assert_eq!(
            backport_branch_name("release-1.25", "release-1.23", "release-"),
            "backport-release-1.25-release-1.23"
        );
    }

    #[test]
    fn test_labels_to_propagate() {
        let mut pr = github::PullRequest::new();
        assert!(labels_to_propagate(&pr).is_empty());

        pr.labels = Some(vec![
            github::Label::new("backport-1.0"),
            github::Label::new("Backport-master"),
            github::Label::new("failed-backport"),
            github::Label::new("skip-windows"),
            github::Label::new("needs-backport-review"),
        ]);
        assert_eq!(
            labels_to_propagate(&pr),
            vec!["skip-windows", "needs-backport-review"]
        );
    }

    #[test]
    fn test_make_merge_desc() {
        let desc = make_merge_desc(
            (
                String::from("Yay, I made a change (#99)"),
                String::from("here is more data about it"),
            ),
            "abcdef",
            99,
            "release/target_branch",
            "source_branch",
            "release/",
        );

        assert_eq!(desc.0, "source_branch->target_branch: Yay, I made a change");
        assert_eq!(
            desc.1,
            "here is more data about it\n\n(cherry-picked from abcdef, PR #99)"
        );
    }

    #[test]
    fn test_make_merge_desc_no_body() {
        let desc = make_merge_desc(
            (String::from("Yay, I made a change (#99)"), String::from("")),
            "abcdef",
            99,
            "the-release-target_branch",
            "source_branch",
            "the-release-",
        );

        assert_eq!(desc.0, "source_branch->target_branch: Yay, I made a change");
        assert_eq!(desc.1, "(cherry-picked from abcdef, PR #99)");
    }

    #[test]
    fn test_make_merge_desc_no_release_branch() {
        let desc = make_merge_desc(
            (String::from("Yay, I made a change (#99)"), String::from("")),
            "abcdef",
            99,
            "other_branch",
            "source_branch",
            "release/",
        );

        assert_eq!(desc.0, "source_branch->other_branch: Yay, I made a change");
        assert_eq!(desc.1, "(cherry-picked from abcdef, PR #99)");
    }

    #[test]
    fn test_make_merge_desc_from_release_branch() {
        let desc = make_merge_desc(
            (String::from("Yay, I made a change (#99)"), String::from("")),
            "abcdef",
            99,
            "release-other_branch",
            "release-source_branch",
            "release-",
        );

        assert_eq!(desc.0, "source_branch->other_branch: Yay, I made a change");
        assert_eq!(desc.1, "(cherry-picked from abcdef, PR #99)");
    }

    #[test]
    fn test_make_merge_desc_multi1() {
        let desc = make_merge_desc(
            (
                String::from("prev_branch->source_branch: Yay, I made a change (#99)"),
                String::from(""),
            ),
            "abcdef",
            99,
            "other_branch",
            "source_branch",
            "release/",
        );

        assert_eq!(desc.0, "source_branch->other_branch: Yay, I made a change");
        assert_eq!(desc.1, "(cherry-picked from abcdef, PR #99)");
    }

    #[test]
    fn test_make_merge_desc_multi2() {
        let desc = make_merge_desc(
            (
                String::from(
                    "prev_branch->source_branch: more_branches->prev_branch: Yay, I made a change (#99)",
                ),
                String::from(""),
            ),
            "abcdef",
            99,
            "other_branch",
            "source_branch",
            "release/",
        );

        assert_eq!(desc.0, "source_branch->other_branch: Yay, I made a change");
        assert_eq!(desc.1, "(cherry-picked from abcdef, PR #99)");
    }
}
