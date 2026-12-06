//! スリープ中の Railway サービスを起こすための接続リトライ。
//!
//! Railway の App Sleeping は、公開URL経由なら起床を最大10秒待たせてくれるが、
//! **プライベートネットワーク経由では待たない**（Railway スタッフ回答）。
//! 最初の接続はサービスを起こすだけで、そのリクエスト自体は connection refused で落ちる。
//! securities-auto で 2026-11-16 に実際に起きた事象で、呼び出し側のリトライで解消した。
//!
//! リトライするのは**接続エラーだけ**。接続が確立していなければリクエストは相手に届いて
//! おらず、やり直しても二重実行にならない。応答待ちのタイムアウトや HTTP エラー応答は
//! リトライしない —— agent-wrapper 側で Claude の生成が走っている可能性があり、
//! やり直すと二重生成・二重投稿になりうるため。

use std::time::Duration;

/// リトライ前の待ち時間。1回目5秒・2回目10秒で、最大約15秒延びる。
/// post-tick の TICK_TIMEOUT（230秒）には十分収まる
const BACKOFF: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(10)];

/// 接続エラーのときだけ再送する。
///
/// `send` は毎回新しいリクエストを組み立てるクロージャ。
/// reqwest の `RequestBuilder` は `send()` で消費されるため、使い回せない。
pub async fn send_with_wake_retry<F, Fut>(
    url: &str,
    send: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    let mut attempt = 0;
    loop {
        match send().await {
            Ok(res) => return Ok(res),
            Err(e) if e.is_connect() && attempt < BACKOFF.len() => {
                let wait = BACKOFF[attempt];
                attempt += 1;
                eprintln!(
                    "接続できませんでした（スリープ中の可能性）。{}秒後に再試行 {}/{}: {}",
                    wait.as_secs(),
                    attempt,
                    BACKOFF.len(),
                    url
                );
                tokio::time::sleep(wait).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// 確実に閉じているポートを得る（バインドしてすぐ解放する）
    fn closed_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn retries_connect_error_then_succeeds_when_server_comes_up() {
        let port = closed_port();
        let url = format!("http://127.0.0.1:{}/", port);

        // 2回目の試行までにサーバーを起こす（スリープからの起床を模す）
        let listen_url = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let listener = tokio::net::TcpListener::bind(
                listen_url.trim_start_matches("http://").trim_end_matches('/'),
            )
            .await
            .unwrap();
            // 1接続だけ受けて 200 を返す
            if let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });

        let client = reqwest::Client::new();
        let u = url.clone();
        let res = send_with_wake_retry(&url, || client.get(&u).send()).await;

        assert!(res.is_ok(), "リトライで成功するはず: {:?}", res.err());
        assert_eq!(res.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn gives_up_after_two_retries_when_server_never_comes_up() {
        let port = closed_port();
        let url = format!("http://127.0.0.1:{}/", port);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let client = reqwest::Client::new();
        let u = url.clone();

        let res = send_with_wake_retry(&url, || {
            c.fetch_add(1, Ordering::SeqCst);
            client.get(&u).send()
        })
        .await;

        assert!(res.is_err(), "ずっと落ちているなら失敗するはず");
        assert!(res.unwrap_err().is_connect());
        // 初回 + リトライ2回 = 3回
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_http_error_response() {
        // 500 はリトライしない。agent-wrapper 側で生成が走っている可能性があるため
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                if let Ok((mut sock, _)) = listener.accept().await {
                    use tokio::io::AsyncWriteExt;
                    let _ = sock
                        .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\nng")
                        .await;
                    let _ = sock.flush().await;
                }
            }
        });

        let url = format!("http://{}/", addr);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let client = reqwest::Client::new();
        let u = url.clone();

        let res = send_with_wake_retry(&url, || {
            c.fetch_add(1, Ordering::SeqCst);
            client.get(&u).send()
        })
        .await;

        // 500 は Ok として返る（status は呼び出し側が見る）
        assert_eq!(res.unwrap().status(), 500);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "HTTPエラーは再送しない");
    }

    #[tokio::test]
    async fn does_not_retry_timeout() {
        // 応答を返さないサーバー。タイムアウトはリトライしない
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                if let Ok((sock, _)) = listener.accept().await {
                    held.push(sock); // 接続は受けるが応答しない
                }
            }
        });

        let url = format!("http://{}/", addr);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let u = url.clone();

        let res = send_with_wake_retry(&url, || {
            c.fetch_add(1, Ordering::SeqCst);
            client.get(&u).send()
        })
        .await;

        let err = res.unwrap_err();
        assert!(err.is_timeout(), "タイムアウトのはず: {:?}", err);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "タイムアウトは再送しない");
    }
}
