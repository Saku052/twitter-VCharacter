mod config;
mod ports;
mod adapters;
mod domain;

use config::build_app;
use domain::memo::validate_memo;
use crate::ports::{ai_generator::AiGenerator, youtube_port::YoutubePort, memo_writer::MemoWriter, qiita_port::QiitaPort, agent_port::AgentPort};

// 2026-11-15: OpenAI から Claude に移行（クレジット切れで生成が止まったため）。
// メモ生成は量が多く単純なので、安価な Haiku を使う
// モデルの選択は agent-wrapper 側が持つ。記録用の名前だけ渡す
const MODEL: &str = "agent-wrapper";
// 1回のバッチでQiitaから投入するメモの上限。一括投入を防ぎつつ、
// 未処理記事は次回以降のバッチで順次消化される
const QIITA_MAX_PER_RUN: usize = 3;
const SYSTEM: &str = "<role>さく担当の編集者。ネタ元を読んで、さくが話したくなりそうなポイントだけ抜き出す</role>
<task>渡された情報（[YouTube動画]または[Qiita記事]）を読み、ネタにできそうな『気づき』『学び』『感想の種』を日本語の短いメモとして1個出力する</task>
<rules>
- ハッシュタグや絵文字は付けない
- 事実をそのまま要約するのではなく『これ面白いな』『これ自分でも試したい』のような感想・気づきの形に変換する
- ゲーム開発・エンジニアリングどちらの専門用語も無理に避けず、ただし社会人1年目が背伸びしすぎない温度感で
- コードや型名、ゲームエンジン特有の用語など込み入った専門用語は、メモの時点で噛み砕く（ツイート生成側では元情報を参照できないため）
- 50文字以内
</rules>";


#[tokio::main]
async fn main() {
    let app = build_app().await.unwrap();

    let mut success_count = 0;
    let mut failure_count = 0;
    // 入口ゲート（validate_memo）で弾いた件数。ゲートが正しく働いた結果なので失敗とは分けて数える
    let mut rejected_count = 0;

    // YouTube処理
    let videos = match app.0.fetch_recent_videos().await {
        Ok(videos) => videos,
        Err(e) => {
            eprintln!("YouTube動画一覧の取得に失敗: {:?}", e);
            failure_count += 1;
            Vec::new()
        }
    };
    let youtube_total = videos.len();

    for video in videos {
        match app.2.is_processed(&video.video_id).await {
            Ok(true) => {
                println!("スキップ: すでに処理済み video_id={}", video.video_id);
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("処理済み判定に失敗 video_id={}: {:?}", video.video_id, e);
                failure_count += 1;
                continue;
            }
        }

        let input = format!("[YouTube動画] タイトル: {}\n{}", video.title, video.description);
        let ai = match app.1.generate(&input, MODEL, SYSTEM).await {
            Ok(ai) => ai,
            Err(e) => {
                eprintln!("AI生成に失敗 video_id={}: {:?}", video.video_id, e);
                failure_count += 1;
                continue;
            }
        };

        let memo = format!("メモ: {}", ai);
        println!("{}", memo);

        if let Err(reason) = validate_memo(&memo) {
            eprintln!("ゲートで棄却 source=youtube video_id={} reason={:?}: {}", video.video_id, reason, memo);
            rejected_count += 1;
            continue;
        }

        match app.2.insert_memo(&memo, &video.video_id).await {
            Ok(()) => success_count += 1,
            Err(e) => {
                eprintln!("memo_mqへの書き込みに失敗 video_id={}: {:?}", video.video_id, e);
                failure_count += 1;
            }
        }
    }

    // Qiita処理
    let articles = match app.3.fetch_trending_articles().await {
        Ok(articles) => articles,
        Err(e) => {
            eprintln!("Qiita記事一覧の取得に失敗: {:?}", e);
            failure_count += 1;
            Vec::new()
        }
    };
    // 実際に処理を試みた件数だけを数える（取得件数=分母にすると、
    // 処理済みスキップが増えるほど成功率が低く見えてしまうため）
    let mut qiita_total = 0;
    let mut qiita_inserted = 0;

    for article in articles {
        // 1回のバッチで投入する上限。残りは次回以降に回す
        if qiita_inserted >= QIITA_MAX_PER_RUN {
            break;
        }

        match app.2.is_qiita_processed(&article.article_id).await {
            Ok(true) => {
                println!("スキップ: すでに処理済み article_id={}", article.article_id);
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("処理済み判定に失敗 article_id={}: {:?}", article.article_id, e);
                failure_count += 1;
                continue;
            }
        }

        qiita_total += 1;

        let input = format!("[Qiita記事] タイトル: {}\n{}", article.title, article.body_excerpt);
        let ai = match app.1.generate(&input, MODEL, SYSTEM).await {
            Ok(ai) => ai,
            Err(e) => {
                eprintln!("AI生成に失敗 article_id={}: {:?}", article.article_id, e);
                failure_count += 1;
                continue;
            }
        };

        let memo = format!("メモ: {}", ai);
        println!("{}", memo);

        if let Err(reason) = validate_memo(&memo) {
            eprintln!("ゲートで棄却 source=qiita article_id={} reason={:?}: {}", article.article_id, reason, memo);
            rejected_count += 1;
            continue;
        }

        match app.2.insert_qiita_memo(&memo, &article.article_id).await {
            Ok(()) => {
                success_count += 1;
                qiita_inserted += 1;
            }
            Err(e) => {
                eprintln!("memo_mqへの書き込みに失敗 article_id={}: {:?}", article.article_id, e);
                failure_count += 1;
            }
        }
    }

    // Agent SDK処理
    let agent_total = match app.4.investigate().await {
        Ok(memos) => {
            let agent_total = memos.len();
            for memo in memos {
                if let Err(reason) = validate_memo(&memo) {
                    eprintln!("ゲートで棄却 source=agent reason={:?}: {}", reason, memo);
                    rejected_count += 1;
                    continue;
                }
                match app.2.insert_agent_memo(&memo).await {
                    Ok(()) => {
                        println!("Agent由来メモを保存しました");
                        success_count += 1;
                    }
                    Err(e) => {
                        eprintln!("Agent由来メモのmemo_mqへの書き込みに失敗: {:?}", e);
                        failure_count += 1;
                    }
                }
            }
            agent_total
        }
        Err(e) => {
            eprintln!("Agent調査に失敗: {:?}", e);
            failure_count += 1;
            1 // 調査自体の失敗も1件の試行として数える
        }
    };
    let total = youtube_total + qiita_total + agent_total;
    println!("バッチ終了: {}件中{}件成功（ゲートで棄却{}件）", total, success_count, rejected_count);

    // 1件も入らなかった日は、失敗でも全件棄却でも異常として Railway 上で FAILED にする
    if (failure_count > 0 || rejected_count > 0) && success_count == 0 {
        eprintln!("処理を試みた{}件が全件失敗または棄却のためエラー終了します", failure_count + rejected_count);
        std::process::exit(1);
    }
}
