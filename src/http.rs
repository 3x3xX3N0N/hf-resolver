//! HTTP: the paged catalogue and its history, read-only. Nothing here calls the Hub; the sync loop does.
use crate::history;
use crate::store::{self, Filter, PageErr, Sort, Store};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone)]
pub struct App {
    cat: Store,
    hist: Store,
}

fn err(status: u16, code: &str, message: &str) -> Response {
    (StatusCode::from_u16(status).unwrap(), Json(json!({"error": {"code": code, "message": message}}))).into_response()
}

fn internal(op: &str, e: anyhow::Error) -> Response {
    crate::log("error", json!({"op": op, "err": e.to_string()}));
    err(500, "internal", "Catalogue read failed.")
}

fn page_answer(r: anyhow::Result<Result<Value, PageErr>>) -> Response {
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(PageErr::BadCursor)) => err(400, "bad_cursor", "That cursor isn't one of ours."),
        Ok(Err(PageErr::StaleCursor)) => {
            err(400, "stale_cursor", "The list was re-ranked since this cursor was cut, or the filters changed. Start again from page 1.")
        }
        Err(e) => internal("page", e),
    }
}

fn json_answer(op: &str, r: anyhow::Result<Value>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(op, e),
    }
}

pub fn router(cat: Store, hist: Store) -> Router {
    Router::new()
        .route("/", get(|| async { axum::response::Html(include_str!("../web/index.html")) }))
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/library", get(library))
        .route("/v1/library/authors", get(authors))
        .route("/v1/library/arches", get(arches))
        .route("/v1/library/{author}/{name}", get(one))
        .route("/v1/history/coverage", get(coverage))
        .route("/v1/history/days", get(hist_days))
        .route("/v1/history/top", get(hist_top))
        .route("/v1/history/all", get(hist_all))
        .route("/v1/history/author/{author}", get(hist_author))
        .route("/v1/history/arch/{arch}", get(hist_arch))
        .route("/v1/history/repo/{author}/{name}", get(hist_repo))
        .route("/v1/gainers", get(gainers))
        .route("/v1/sync", get(sync_status))
        .fallback(|| async { err(404, "not_found", "No such route.") })
        .with_state(App { cat, hist })
}

#[derive(Deserialize)]
struct LibQ {
    sort: Option<String>,
    author: Option<String>,
    q: Option<String>,
    arch: Option<String>,
    licence: Option<String>,
    open: Option<bool>,
    limit: Option<u32>,
    cursor: Option<String>,
}

async fn library(State(app): State<App>, Query(q): Query<LibQ>) -> Response {
    let Some(sort) = Sort::parse(q.sort.as_deref().unwrap_or("author")) else {
        return err(400, "bad_sort", "sort is one of author, popular, loved, trending, name, recent.");
    };
    let f = Filter { author: q.author, q: q.q, arch: q.arch, licence: q.licence, open_only: q.open.unwrap_or(false) };
    let (limit, cursor) = (q.limit.unwrap_or(50), q.cursor);
    page_answer(app.cat.run(move |c| store::page(c, sort, &f, limit, cursor.as_deref())).await)
}

#[derive(Deserialize)]
struct AuthQ {
    sort: Option<String>,
    q: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

async fn authors(State(app): State<App>, Query(q): Query<AuthQ>) -> Response {
    let by_name = match q.sort.as_deref().unwrap_or("popular") {
        "popular" => false,
        "name" => true,
        _ => return err(400, "bad_sort", "sort is popular or name."),
    };
    let (limit, cursor, qq) = (q.limit.unwrap_or(50), q.cursor, q.q);
    page_answer(app.cat.run(move |c| store::authors(c, by_name, qq.as_deref(), limit, cursor.as_deref())).await)
}

async fn one(State(app): State<App>, Path((author, name)): Path<(String, String)>) -> Response {
    let id = format!("{author}/{name}");
    match app.cat.run(move |c| store::get_repo(c, &id)).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => err(404, "model_unknown", "Not in the catalogue (yet): it may be new since the last poll, or not a GGUF repo."),
        Err(e) => internal("get_repo", e),
    }
}

async fn arches(State(app): State<App>) -> Response {
    json_answer("arches", app.cat.run(|c| store::arches(c)).await)
}

async fn sync_status(State(app): State<App>) -> Response {
    let cat = app.cat.run(|c| store::stats(c)).await;
    let hist = app.hist.run(|c| history::coverage(c)).await;
    match (cat, hist) {
        (Ok(mut v), Ok(h)) => {
            v["history"] = h;
            Json(v).into_response()
        }
        (Err(e), _) | (_, Err(e)) => internal("sync_status", e),
    }
}

// ---------------------------------------------------------------- history

async fn coverage(State(app): State<App>) -> Response {
    json_answer("coverage", app.hist.run(|c| history::coverage(c)).await)
}

async fn hist_days(State(app): State<App>) -> Response {
    json_answer("hist_days", app.hist.run(|c| history::days(c)).await)
}

#[derive(Deserialize)]
struct TopQ {
    date: Option<String>,
    metric: Option<String>,
    author: Option<String>,
    arch: Option<String>,
    q: Option<String>,
    limit: Option<i64>,
}

async fn hist_top(State(app): State<App>, Query(q): Query<TopQ>) -> Response {
    let metric = q.metric.unwrap_or_else(|| "trending".into());
    if !history::TOP_METRICS.contains(&metric.as_str()) {
        return err(400, "bad_metric", "metric is one of trending, downloads_day, downloads_30d, likes, rising.");
    }
    if q.date.as_deref().is_some_and(|d| !d.is_empty() && history::day_of(d).is_none()) {
        return err(400, "bad_date", "date is YYYY-MM-DD.");
    }
    let tq = history::TopQuery {
        date: q.date.filter(|d| !d.is_empty()),
        metric,
        author: q.author,
        arch: q.arch,
        q: q.q,
        limit: q.limit.unwrap_or(100),
    };
    json_answer("hist_top", app.hist.run(move |c| history::top_on(c, &tq)).await)
}

async fn hist_all(State(app): State<App>) -> Response {
    json_answer("hist_all", app.hist.run(|c| history::agg_history(c, "all", "*")).await)
}

async fn hist_author(State(app): State<App>, Path(author): Path<String>) -> Response {
    json_answer("hist_author", app.hist.run(move |c| history::agg_history(c, "author", &author)).await)
}

async fn hist_arch(State(app): State<App>, Path(arch): Path<String>) -> Response {
    json_answer("hist_arch", app.hist.run(move |c| history::agg_history(c, "arch", &arch)).await)
}

async fn hist_repo(State(app): State<App>, Path((author, name)): Path<(String, String)>) -> Response {
    let id = format!("{author}/{name}");
    match app.hist.run(move |c| history::repo_history(c, &id)).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => err(404, "no_history", "No history recorded for that repo yet."),
        Err(e) => internal("hist_repo", e),
    }
}

#[derive(Deserialize)]
struct GainQ {
    metric: Option<String>,
    window: Option<i64>,
    limit: Option<i64>,
}

async fn gainers(State(app): State<App>, Query(q): Query<GainQ>) -> Response {
    let metric = q.metric.unwrap_or_else(|| "downloads".into());
    if !history::METRICS.contains(&metric.as_str()) {
        return err(400, "bad_metric", "metric is downloads or likes.");
    }
    let win = q.window.unwrap_or(7);
    if !history::WINDOWS.contains(&win) {
        return err(400, "bad_window", "window is 1, 7 or 30 (days).");
    }
    let limit = q.limit.unwrap_or(50);
    json_answer("gainers", app.hist.run(move |c| history::gainers(c, &metric, win, limit)).await)
}
