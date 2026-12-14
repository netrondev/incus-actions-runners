//! The merge queue, workflow runs and pull requests, through the `gh` command (its own login).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

const QUERY: &str = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){
  url
  mergeQueue{url entries(first:30){totalCount nodes{position state enqueuedAt estimatedTimeToMerge
    enqueuer{login} pullRequest{number title url}}}}
  pullRequests(states:OPEN,first:20,orderBy:{field:UPDATED_AT,direction:DESC}){totalCount nodes{
    number title url isDraft updatedAt isInMergeQueue author{login} autoMergeRequest{enabledAt}
    commits(last:1){nodes{commit{statusCheckRollup{state}}}}}}
}}";

async fn gh(args: &[&str]) -> Result<Value> {
    let run = Command::new("gh").args(args).kill_on_drop(true).output();
    let out = timeout(Duration::from_secs(30), run)
        .await
        .context("GitHub did not answer in 30s")?
        .context("starting gh (is the GitHub CLI installed?)")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{}", stderr.lines().next().unwrap_or("gh failed"));
    }
    serde_json::from_slice(&out.stdout).context("gh's answer was not JSON")
}

pub async fn repo(full_name: &str) -> Result<Value> {
    let (owner, name) = full_name.split_once('/').context("not owner/name")?;
    let (query, owner, name) = (
        format!("query={QUERY}"),
        format!("owner={owner}"),
        format!("name={name}"),
    );
    let graph_args = ["api", "graphql", "-f", &query, "-f", &owner, "-f", &name];
    let runs_path = format!("repos/{full_name}/actions/runs?per_page=20");
    let runs_args = ["api", &runs_path];
    let (graph, runs) = tokio::try_join!(gh(&graph_args), gh(&runs_args))?;
    let repo = &graph["data"]["repository"];

    let mut shown = Vec::new();
    for run in runs["workflow_runs"].as_array().into_iter().flatten() {
        let active = run["status"] != "completed";
        // Which runner has which job: only the runs under way are worth the request.
        let jobs = if active {
            let path = format!(
                "repos/{full_name}/actions/runs/{}/jobs?per_page=50",
                run["id"]
            );
            let jobs = gh(&["api", &path]).await.unwrap_or_default();
            jobs["jobs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|j| {
                    json!({ "name": j["name"], "status": j["status"], "conclusion": j["conclusion"],
                        "runner": j["runner_name"], "url": j["html_url"], "started_at": j["started_at"] })
                })
                .collect()
        } else {
            Vec::new()
        };
        shown.push(json!({
            "id": run["id"], "title": run["display_title"], "workflow": run["name"],
            "event": run["event"], "sha": run["head_sha"], "branch": run["head_branch"], "status": run["status"],
            "conclusion": run["conclusion"], "url": run["html_url"],
            "started_at": run["run_started_at"], "updated_at": run["updated_at"], "jobs": jobs,
        }));
    }
    Ok(json!({
        "url": repo["url"],
        "queue": repo["mergeQueue"],
        "prs": repo["pullRequests"],
        "runs": shown,
    }))
}
