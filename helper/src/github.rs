//! GitHub's API, with this host's own token.

use anyhow::{Context, Result};
use serde_json::Value;

use crate::{cmd, host::read_text, sys::Host};

impl Host {
    /// Null when GitHub answers with nothing, as to a DELETE.
    pub fn github(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let token = read_text(&self.paths.etc.join("token"));
        // On its input, so the token is not in the list of processes.
        let headers = format!(
            "Authorization: Bearer {}\nAccept: application/vnd.github+json\nX-GitHub-Api-Version: 2022-11-28\n",
            token.trim()
        );
        let mut call = cmd!["curl", "-fsS", "--max-time", "30", "-X", method, "-H", "@-"]
            .input(headers)
            .limit(60);
        if let Some(body) = body {
            call = call.args(["-d".to_owned(), body.to_string()]);
        }
        let text = self
            .read(&call.args([format!("https://api.github.com/{path}")]))
            .context("GitHub")?;
        if text.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(&text).context("GitHub's answer")
        }
    }

    /// The ids under which a slot is registered; more than one can be left over from a crash.
    pub fn registered(&self, scope: &str, slot: &str) -> Result<Vec<u64>> {
        let all = self.github(
            "GET",
            &format!("{scope}/actions/runners?per_page=100"),
            None,
        )?;
        let runners = all["runners"]
            .as_array()
            .context("GitHub sent no list of runners")?;
        Ok(runners
            .iter()
            .filter(|r| r["name"] == slot)
            .filter_map(|r| r["id"].as_u64())
            .collect())
    }
}
