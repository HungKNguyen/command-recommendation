//! Refresh the reference-numbers tables in `docs/BENCHMARK.md` from the latest
//! Criterion output in `target/criterion/`. Idempotent. Cells with no matching
//! `estimates.json` render as `—` so the table shape stays stable.
//!
//! Usage: `cargo run --release --bin update_bench_docs`

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

const START_MARKER: &str = "<!-- BENCHMARK_RESULTS_START -->";
const END_MARKER: &str = "<!-- BENCHMARK_RESULTS_END -->";

/// (cell_id, criterion_path_segments) — the mapping from a logical table cell
/// to the Criterion benchmark whose `estimates.json` we read. `cell_id` is a
/// stable identifier the renderer looks up by name.
const CELLS: &[(&str, &str)] = &[
    // Search latency — SQLite
    ("sqlite.single_word.1k",  "fts5_search/q=single_word/1000"),
    ("sqlite.single_word.10k", "fts5_search/q=single_word/10000"),
    ("sqlite.single_word.50k", "fts5_search/q=single_word/50000"),
    ("sqlite.multi_word.1k",   "fts5_search/q=multi_word/1000"),
    ("sqlite.multi_word.10k",  "fts5_search/q=multi_word/10000"),
    ("sqlite.multi_word.50k",  "fts5_search/q=multi_word/50000"),
    ("sqlite.empty.1k",        "empty_query/db_size/1000"),
    ("sqlite.empty.10k",       "empty_query/db_size/10000"),
    ("sqlite.empty.50k",       "empty_query/db_size/50000"),
    ("sqlite.miss.1k",         "fts5_search/q=fts5_miss/1000"),
    ("sqlite.miss.10k",        "fts5_search/q=fts5_miss/10000"),
    ("sqlite.miss.50k",        "fts5_search/q=fts5_miss/50000"),

    // Search latency — MongoDB
    ("mongo.single_word", "mongodb/search_q=single_word_5000"),
    ("mongo.multi_word",  "mongodb/search_q=multi_word_5000"),
    ("mongo.empty",       "mongodb/search_empty_query_5000"),
    ("mongo.miss",        "mongodb/search_q=fts5_miss_5000"),

    // Search latency — MongoDB pipeline scoring
    ("mongo_pipeline.single_word", "mongo_pipeline/search_q=single_word_5000"),
    ("mongo_pipeline.multi_word",  "mongo_pipeline/search_q=multi_word_5000"),
    ("mongo_pipeline.empty",       "mongo_pipeline/search_empty_query_5000"),
    ("mongo_pipeline.miss",        "mongo_pipeline/search_q=fts5_miss_5000"),

    // Writes
    ("save.sqlite",       "save_command"),
    ("save.mongo",        "mongodb_write/save_command"),
    ("transition.sqlite", "record_transition"),
    ("transition.mongo",  "mongodb_write/record_transition"),

    // Scoring engine
    ("score.10",   "score_candidates/10"),
    ("score.200",  "score_candidates/200"),
    ("score.1000", "score_candidates/1000"),

    // Pipeline vs Rust scoring (same query, MongoDB 5k)
    ("vs_rust.pipeline", "mongo_pipeline/vs_rust_pipeline_5000"),
    ("vs_rust.rust",     "mongo_pipeline/vs_rust_rust_scoring_5000"),

    // Embedding inference
    ("embed.short",  "embedding_inference/query/short"),
    ("embed.medium", "embedding_inference/query/medium"),
    ("embed.long",   "embedding_inference/query/long"),
];

fn main() {
    let root = locate_workspace_root().expect("could not find workspace root (no Cargo.toml with [workspace] found)");
    let criterion_dir = root.join("target/criterion");
    let doc_path = root.join("docs/BENCHMARK.md");

    if !criterion_dir.exists() {
        eprintln!("error: {} does not exist — run `cargo bench` first", criterion_dir.display());
        std::process::exit(1);
    }
    if !doc_path.exists() {
        eprintln!("error: {} not found", doc_path.display());
        std::process::exit(1);
    }

    let (estimates, newest_mtime) = load_all_estimates(&criterion_dir);
    let resolved: HashMap<&str, Option<f64>> = CELLS
        .iter()
        .map(|(cell, path)| (*cell, estimates.get(*path).copied()))
        .collect();

    let found = resolved.values().filter(|v| v.is_some()).count();
    let missing = resolved.len() - found;

    let host = host_description();
    let timestamp = newest_mtime
        .map(format_mtime_utc)
        .unwrap_or_else(|| "never".to_string());

    let block = render_block(&resolved, &timestamp, &host);

    let original = fs::read_to_string(&doc_path).expect("read BENCHMARK.md");
    let updated = match replace_between_markers(&original, &block) {
        Some(s) => s,
        None => {
            eprintln!(
                "error: could not find both sentinel markers in {} ({} and {})",
                doc_path.display(), START_MARKER, END_MARKER
            );
            std::process::exit(1);
        }
    };

    if updated == original {
        println!("{}: unchanged ({} cells populated, {} missing)", doc_path.display(), found, missing);
        return;
    }

    // Atomic write: temp file in same dir, then rename.
    let tmp = doc_path.with_extension("md.tmp");
    fs::write(&tmp, &updated).expect("write tmp");
    fs::rename(&tmp, &doc_path).expect("rename tmp");
    println!("Updated {}: {} cells populated, {} missing", doc_path.display(), found, missing);
}

fn locate_workspace_root() -> Option<PathBuf> {
    // Cargo runs `cargo run` from the workspace root by default, so cwd is usually right.
    // Fall back to walking up from CARGO_MANIFEST_DIR (the crate where this bin lives).
    let candidates = std::iter::once(std::env::current_dir().ok())
        .chain(std::iter::once(Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")))))
        .flatten();
    for start in candidates {
        let mut p = start;
        loop {
            let toml = p.join("Cargo.toml");
            if toml.exists() {
                if let Ok(s) = fs::read_to_string(&toml) {
                    if s.contains("[workspace]") {
                        return Some(p);
                    }
                }
            }
            if !p.pop() {
                break;
            }
        }
    }
    None
}

/// Walk `target/criterion/` and parse every `*/new/estimates.json`. Key the
/// returned map by the path segments between `criterion/` and `/new/` — that's
/// the Criterion bench identifier (e.g., `fts5_search/q=single_word/50000`).
/// Returns `(estimates, newest_mtime)`.
fn load_all_estimates(criterion_dir: &Path) -> (HashMap<String, f64>, Option<SystemTime>) {
    let mut out: HashMap<String, f64> = HashMap::new();
    let mut newest: Option<SystemTime> = None;

    fn walk(dir: &Path, criterion_root: &Path, out: &mut HashMap<String, f64>, newest: &mut Option<SystemTime>) {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, criterion_root, out, newest);
            } else if p.file_name().and_then(|s| s.to_str()) == Some("estimates.json") {
                // Only the `new/estimates.json` files — skip `base/` and `change/`.
                let parent = match p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()) {
                    Some(name) => name,
                    None => continue,
                };
                if parent != "new" {
                    continue;
                }
                let bench_dir = p.parent().and_then(|d| d.parent()).expect("bench dir");
                let rel = match bench_dir.strip_prefix(criterion_root) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                let key = rel.to_string_lossy().replace('\\', "/");

                let raw = match fs::read_to_string(&p) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                let v: Value = match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(ns) = v.get("mean").and_then(|m| m.get("point_estimate")).and_then(|x| x.as_f64()) {
                    out.insert(key, ns);
                }
                if let Ok(meta) = fs::metadata(&p) {
                    if let Ok(mtime) = meta.modified() {
                        *newest = Some(match *newest {
                            Some(prev) if prev > mtime => prev,
                            _ => mtime,
                        });
                    }
                }
            }
        }
    }

    walk(criterion_dir, criterion_dir, &mut out, &mut newest);
    (out, newest)
}

/// Format nanoseconds as a short human-readable string: `Xns`, `Xus`, `X.Xms`.
fn fmt_time(ns: f64) -> String {
    if ns < 1_000.0 {
        format!("{}ns", ns.round() as u64)
    } else if ns < 1_000_000.0 {
        format!("{}us", (ns / 1_000.0).round() as u64)
    } else {
        let ms = ns / 1_000_000.0;
        if ms < 10.0 {
            format!("{:.1}ms", ms)
        } else {
            format!("{}ms", ms.round() as u64)
        }
    }
}

fn cell(resolved: &HashMap<&str, Option<f64>>, key: &str) -> String {
    match resolved.get(key).and_then(|o| *o) {
        Some(ns) => fmt_time(ns),
        None => "—".to_string(),
    }
}

fn render_block(resolved: &HashMap<&str, Option<f64>>, timestamp: &str, host: &str) -> String {
    let c = |k: &str| cell(resolved, k);
    let mut out = String::new();
    out.push_str(START_MARKER);
    out.push('\n');
    out.push_str(&format!("_Last updated: {timestamp} · {host}_\n\n"));

    out.push_str("**Search latency (retrieval + scoring):**\n\n");
    out.push_str("| Operation                 | SQLite 1k | SQLite 10k | SQLite 50k | MongoDB 5k | Mongo pipeline 5k |\n");
    out.push_str("| ------------------------- | --------- | ---------- | ---------- | ---------- | ----------------- |\n");
    out.push_str(&format!(
        "| Single word (`cargo`)     | {} | {} | {} | {} | {} |\n",
        c("sqlite.single_word.1k"), c("sqlite.single_word.10k"), c("sqlite.single_word.50k"),
        c("mongo.single_word"), c("mongo_pipeline.single_word"),
    ));
    out.push_str(&format!(
        "| Multi word (`git commit`) | {} | {} | {} | {} | {} |\n",
        c("sqlite.multi_word.1k"), c("sqlite.multi_word.10k"), c("sqlite.multi_word.50k"),
        c("mongo.multi_word"), c("mongo_pipeline.multi_word"),
    ));
    out.push_str(&format!(
        "| Empty query               | {} | {} | {} | {} | {} |\n",
        c("sqlite.empty.1k"), c("sqlite.empty.10k"), c("sqlite.empty.50k"),
        c("mongo.empty"), c("mongo_pipeline.empty"),
    ));
    out.push_str(&format!(
        "| No-match query            | {} | {} | {} | {} | {} |\n",
        c("sqlite.miss.1k"), c("sqlite.miss.10k"), c("sqlite.miss.50k"),
        c("mongo.miss"), c("mongo_pipeline.miss"),
    ));

    out.push_str("\n**Write operations:**\n\n");
    out.push_str("| Operation         | SQLite | MongoDB |\n");
    out.push_str("| ----------------- | ------ | ------- |\n");
    out.push_str(&format!("| Save command      | {} | {} |\n", c("save.sqlite"), c("save.mongo")));
    out.push_str(&format!("| Record transition | {} | {} |\n", c("transition.sqlite"), c("transition.mongo")));

    out.push_str("\n**Scoring engine (pure CPU, no DB):**\n\n");
    out.push_str("| Candidates | Time |\n");
    out.push_str("| ---------- | ---- |\n");
    out.push_str(&format!("| 10         | {} |\n", c("score.10")));
    out.push_str(&format!("| 200        | {} |\n", c("score.200")));
    out.push_str(&format!("| 1000       | {} |\n", c("score.1000")));

    out.push_str("\n**Pipeline vs Rust scoring (MongoDB 5k, same query):**\n\n");
    out.push_str("| Path                                 | Time |\n");
    out.push_str("| ------------------------------------ | ---- |\n");
    out.push_str(&format!("| MongoDB pipeline (all scoring in DB) | {} |\n", c("vs_rust.pipeline")));
    out.push_str(&format!("| MongoDB retrieval + Rust scoring     | {} |\n", c("vs_rust.rust")));

    out.push_str("\n**Embedding inference (+ `accelerate` on macOS):**\n\n");
    out.push_str("| Query length                              | Time |\n");
    out.push_str("| ----------------------------------------- | ---- |\n");
    out.push_str(&format!("| Short (`cargo`)                           | {} |\n", c("embed.short")));
    out.push_str(&format!("| Medium (`git commit -m 'fix'`)            | {} |\n", c("embed.medium")));
    out.push_str(&format!("| Long (`docker compose ... up -d --build`) | {} |\n", c("embed.long")));

    out.push_str(END_MARKER);
    out
}

fn replace_between_markers(doc: &str, new_block: &str) -> Option<String> {
    let start = doc.find(START_MARKER)?;
    let end_after = doc[start..].find(END_MARKER)? + start + END_MARKER.len();
    let mut s = String::with_capacity(doc.len() + new_block.len());
    s.push_str(&doc[..start]);
    s.push_str(new_block);
    s.push_str(&doc[end_after..]);
    Some(s)
}

fn host_description() -> String {
    if let Ok(v) = std::env::var("BENCH_HOST_DESCRIPTION") {
        return v;
    }
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

fn format_mtime_utc(mtime: SystemTime) -> String {
    use chrono::{DateTime, Utc};
    let dt: DateTime<Utc> = mtime.into();
    dt.format("%Y-%m-%d %H:%M UTC").to_string()
}
