//! hf-resolver: our own copy of Hugging Face's GGUF catalogue, kept current, served in pages.
//!
//!   hf-resolver serve     HTTP + the sync loop (first pull if needed, poll, nightly sweep)
//!   hf-resolver pull      one full pull (resumes an interrupted one), then exit
//!   hf-resolver poll      one poll, then exit
//!   hf-resolver sweep     one sweep, then exit
//!   hf-resolver stats     counts + sync state
//!   hf-resolver record    write today's history point for every repo (the sweep does this nightly)
//!   hf-resolver gainers   rebuild the gainers table (after a backfill)
//!
//! Env: HFR_DB (hf-resolver.db), HFR_HIST_DB (history.db next to HFR_DB), HFR_BIND (127.0.0.1:8095), HF_ENDPOINT (https://huggingface.co),
//!      HF_TOKEN (optional; higher rate limits), HFR_POLL_S (300), HFR_SWEEP_H (24), HFR_SYNC (1;
//!      0 = serve only, no Hub traffic).
mod hf;
mod history;
mod http;
mod store;
mod sync;

use std::time::Duration;

pub fn log(event: &str, mut v: serde_json::Value) {
    if let Some(o) = v.as_object_mut() {
        o.insert("event".into(), event.into());
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        o.insert("ts_ms".into(), ms.into());
    }
    println!("{v}");
}

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let db = env("HFR_DB", "hf-resolver.db");
    let st = store::Store::open(&db)?;
    let hist_path = std::env::var("HFR_HIST_DB").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| {
        let p = std::path::Path::new(&db);
        p.with_file_name("history.db").to_string_lossy().to_string()
    });
    // two connections: the writer (record / gainers can take a minute) never blocks API reads
    let hist_w = history::open(&hist_path, &db)?;
    let hist_r = history::open(&hist_path, &db)?;
    let hub = hf::Hub::new(&env("HF_ENDPOINT", "https://huggingface.co"), std::env::var("HF_TOKEN").ok())?;
    match cmd.as_str() {
        "serve" => {
            if env("HFR_SYNC", "1") == "1" {
                let poll = Duration::from_secs(env("HFR_POLL_S", "300").parse().unwrap_or(300));
                let sweep = Duration::from_secs(3600 * env("HFR_SWEEP_H", "24").parse::<u64>().unwrap_or(24));
                tokio::spawn(sync::run_forever(hub, st.clone(), hist_w, poll, sweep));
            }
            let bind = env("HFR_BIND", "127.0.0.1:8095");
            let lst = tokio::net::TcpListener::bind(&bind).await?;
            log("serving", serde_json::json!({"bind": bind}));
            axum::serve(lst, http::router(st, hist_r))
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        "pull" => sync::pull(&hub, &st).await?,
        "poll" => log("poll", serde_json::json!({"rows": sync::poll(&hub, &st).await?})),
        "sweep" => sync::sweep(&hub, &st, Some(&hist_w)).await?,
        "record" => log("history_recorded", hist_w.run(|c| history::record_day(c, None)).await?),
        "gainers" => log("gainers", serde_json::json!({"rows": hist_w.run(|c| history::rebuild_gainers(c)).await?})),
        "stats" => println!("{}", serde_json::to_string_pretty(&st.run(|c| store::stats(c)).await?)?),
        _ => {
            eprintln!("usage: hf-resolver serve | pull | poll | sweep | stats | record | gainers");
            std::process::exit(2)
        }
    }
    Ok(())
}
