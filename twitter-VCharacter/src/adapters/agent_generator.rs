use anyhow::{Context, Result};
use async_trait::async_trait;
use crate::adapters::wake_retry::send_with_wake_retry;
use crate::ports::ai_generator::AiGenerator;

/// agent-wrapper の `/generate` 経由でテキストを生成する。
///
/// OpenAI から移行した理由: クレジット切れで投稿が2度止まったため
/// （2026-10-04 / 11-15、合計約1ヶ月）。
///
/// Anthropic の Messages API を直接叩くのではなく agent-wrapper を経由するのは、
/// 同サービスが Claude Code のサブスク認証（CLAUDE_CODE_OAUTH_TOKEN）を既に持っており、
/// API キーの追加発行も従量課金も不要なため。
///
/// モデルの選択は agent-wrapper 側（GENERATION_MODEL）に任せる。
/// `model` 引数は AiGenerator のシグネチャ上受け取るが使わない。
pub struct AgentGeneratorClient {
    base_url: String,
    api_key: String,
}

impl AgentGeneratorClient {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url: base_url.trim_end_matches('/').to_string(), api_key }
    }
}

#[async_trait]
impl AiGenerator for AgentGeneratorClient {
    async fn generate(&self, memo: &str, _model: &str, system: &str) -> Result<String> {
        let client = reqwest::Client::new();
        let url = format!("{}/generate", self.base_url);
        let payload = serde_json::json!({ "prompt": memo, "system": system });

        // agent-wrapper はスリープしうるので、接続エラーだけ再送して起床を待つ
        let response = send_with_wake_retry(&url, || {
            client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .json(&payload)
                .send()
        })
        .await
        .context("agent-wrapper への接続に失敗しました")?;

        // エラー本文をそのまま残す。旧 OpenAI 実装は一律「レスポンスが不正です」としており、
        // クレジット切れ(credit_balance_exhausted)の特定に時間がかかった
        let status = response.status();
        let body = response.text().await.context("レスポンスの読み取りに失敗しました")?;

        if !status.is_success() {
            anyhow::bail!("agent-wrapper がエラーを返しました ({}): {}", status, body);
        }

        let json: serde_json::Value =
            serde_json::from_str(&body).context("レスポンスのJSON解釈に失敗しました")?;

        let text = json["text"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("応答に text が含まれていません: {}", body))?;

        Ok(text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{MockServer, Mock, ResponseTemplate};
    use wiremock::matchers::{method, path, header, body_json};

    #[tokio::test]
    async fn posts_prompt_and_system_then_returns_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .and(header("x-api-key", "k"))
            .and(body_json(serde_json::json!({ "prompt": "メモ", "system": "システム" })))
            .respond_with(ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "text": "生成された本文" })))
            .mount(&server)
            .await;

        let client = AgentGeneratorClient::new(server.uri(), "k".into());
        let got = client.generate("メモ", "unused", "システム").await.unwrap();
        assert_eq!(got, "生成された本文");
    }

    #[tokio::test]
    async fn trailing_slash_in_base_url_is_tolerated() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .respond_with(ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "text": "ok" })))
            .mount(&server)
            .await;

        let client = AgentGeneratorClient::new(format!("{}/", server.uri()), "k".into());
        assert_eq!(client.generate("m", "unused", "s").await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn surfaces_error_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502)
                .set_body_json(serde_json::json!({ "detail": "generation failed: credit exhausted" })))
            .mount(&server)
            .await;

        let client = AgentGeneratorClient::new(server.uri(), "k".into());
        let msg = format!("{}", client.generate("m", "unused", "s").await.unwrap_err());
        assert!(msg.contains("502"), "ステータスが含まれない: {}", msg);
        assert!(msg.contains("credit exhausted"), "原因が含まれない: {}", msg);
    }

    #[tokio::test]
    async fn errors_when_text_is_missing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let client = AgentGeneratorClient::new(server.uri(), "k".into());
        assert!(client.generate("m", "unused", "s").await.is_err());
    }
}
