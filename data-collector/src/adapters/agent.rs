use async_trait::async_trait;
use anyhow::Result;
use crate::adapters::wake_retry::send_with_wake_retry;
use crate::ports::agent_port::AgentPort;

pub struct AgentClient {
    base_url: String,
    api_key: String,
}

impl AgentClient {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

#[async_trait]
impl AgentPort for AgentClient {
    async fn investigate(&self) -> Result<Vec<String>> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(1200))
            .build()?;

        let url = format!("{}/investigate", self.base_url);

        // agent-wrapper はスリープしうるので、接続エラーだけ再送して起床を待つ
        let response = send_with_wake_retry(&url, || {
            client.post(&url).header("X-API-Key", &self.api_key).send()
        })
        .await?;

        // error_for_status() は本文を捨てるため、自前で中身を残す。
        // /investigate は失敗時に "investigation failed: ..." を detail に入れてくる
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            anyhow::bail!("agent-wrapper がエラーを返しました ({}): {}", status, body);
        }

        let parsed: InvestigateResponse = serde_json::from_str(&body)?;
        Ok(parsed.memos)
    }
}

#[derive(serde::Deserialize)]
struct InvestigateResponse {
    memos: Vec<String>,
}
