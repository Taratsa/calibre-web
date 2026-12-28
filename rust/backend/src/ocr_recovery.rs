//! Explicit, loopback-only retries of sparse cached PDFs. Never queue these from a public reader.
use super::{
    Book, Config, Document, cache_file_name, cache_key, document_path, load_cached, save_cache,
};
use crate::{
    AppState, analysis_job,
    jobs::{Ctx, Job},
    ocr_job,
};
use axum::{
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;
use std::{collections::HashSet, net::SocketAddr, sync::Arc, time::Instant};

const NAME: &str = "Sparse OCR recovery";

pub(crate) async fn queue(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: String,
) -> Response {
    use analysis_job::json_response;
    if !peer.ip().is_loopback() {
        return json_response(StatusCode::FORBIDDEN, json!({"error":"loopback only"}));
    }
    let ids = body
        .trim()
        .split(',')
        .map(|s| s.trim().parse::<i64>())
        .collect::<Result<Vec<_>, _>>();
    let Ok(ids) = ids else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error":"expected comma-separated book IDs"}),
        );
    };
    if ids.len() > 100 || ids.iter().any(|id| *id <= 0) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error":"select 1–100 positive IDs"}),
        );
    }
    let settings = match state.settings().await {
        Ok(s) if !s.use_google_drive => s,
        _ => {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":"local library required"}),
            );
        }
    };
    if state
        .queue()
        .tasks()
        .iter()
        .any(|t| t.name == NAME && !t.stat.dead())
    {
        return json_response(
            StatusCode::CONFLICT,
            json!({"error":"recovery already queued"}),
        );
    }
    let config = Config {
        library: settings.book_path().to_owned(),
        cache_dir: state.ocr_cache_directory.clone(),
        index_fulltext: true,
    };
    let task_id = state.queue().add(
        None,
        Recovery {
            ids,
            config,
            db: settings.metadata_db(),
            state: Arc::downgrade(&state),
        },
        false,
    );
    json_response(StatusCode::OK, json!({"task_id":task_id}))
}

struct Recovery {
    ids: Vec<i64>,
    config: Config,
    db: std::path::PathBuf,
    state: std::sync::Weak<AppState>,
}

// Ignore markup, numbers and short OCR fragments. A vocabulary floor also rejects repeated noise.
fn words(html: &str) -> (usize, usize) {
    let mut count = 0;
    let mut unique = HashSet::new();
    for block in text_html::html_to_blocks(html) {
        for word in block
            .split(|c: char| !c.is_alphabetic())
            .filter(|s| s.chars().nth(2).is_some())
        {
            count += 1;
            if unique.len() < 100 {
                unique.insert(word.to_lowercase());
            }
        }
    }
    (count, unique.len())
}

fn improves(old: usize, pages: usize, new: &Document) -> bool {
    if pages == 0 || new.page_count != pages as i64 {
        return false;
    }
    let (count, unique) = words(&new.markdown_html);
    count / pages >= 100 && count >= old * 2 && unique >= 100
}

impl Recovery {
    fn recover(
        &self,
        book: &Book,
        ctx: &Ctx,
        index: usize,
        total: usize,
        changed: &mut usize,
    ) -> Result<(), String> {
        let file = document_path(&self.config, book, "PDF").map_err(|e| e.to_string())?;
        let current = || {
            std::fs::metadata(&file)
                .ok()
                .and_then(|m| cache_key(book, "PDF", &m))
                .ok_or("PDF missing")
        };
        let key = current()?;
        let name = cache_file_name(&key.as_key());
        let Some(old) = load_cached(&self.config, &key) else {
            return Ok(());
        };
        let pages = usize::try_from(old.page_count).unwrap_or(0);
        let before = words(&old.markdown_html).0;
        if pages == 0 || before / pages >= 100 {
            return Ok(());
        }
        let started = Instant::now();
        let progress = |done: u64, n: u64| {
            if n > 0 {
                ctx.progress((index as f64 + done as f64 / n as f64) / total as f64)
            }
        };
        let outcome = super::stream_pdf(&file, Some(&progress)).map(|s| Document {
            markdown_html: crate::ocr_epub::clean_string(&s.content),
            page_count: s.page_count,
            pages_routed_to_ocr: s.pages_routed_to_ocr,
            processing_time_ms: s.elapsed_ms,
        });
        super::log_attempt(&self.config, book, "PDF", started, &outcome);
        let new = outcome.map_err(|e| e.to_string())?;
        if !improves(before, pages, &new) || ctx.cancelled() {
            return Ok(());
        }
        analysis_job::replace_ocr(&self.config.cache_dir, &name, || {
            if ctx.cancelled()
                || current().map(|k| cache_file_name(&k.as_key())).as_ref() != Ok(&name)
                || !load_cached(&self.config, &key)
                    .is_some_and(|d| d.markdown_html == old.markdown_html)
            {
                return Err(std::io::Error::other("cancelled or source changed"));
            }
            save_cache(&self.config.cache_dir, &name, &key.as_key(), &new)
        })?;
        *changed += 1;
        tracing::info!(book = book.id, before, pages, "Replaced sparse OCR");
        if let Some(luxir) = crate::luxir::Luxir::from_env() {
            tokio::runtime::Handle::current()
                .block_on(luxir.replace_format(book.id, "PDF", &new.markdown_html))
                .map_err(|e| format!("cache saved but indexing failed: {e}"))?;
        }
        Ok(())
    }
}

impl Job for Recovery {
    fn name(&self) -> String {
        NAME.to_owned()
    }
    fn cancellable(&self) -> bool {
        true
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let mut rows = ocr_job::scan_rows(&self.db, &self.ids)?;
        rows.retain(|r| r.format == "PDF");
        rows.sort_by_key(|r| self.ids.iter().position(|id| *id == r.book));
        let total = rows.len();
        if total == 0 {
            return Err("No selected PDFs found".into());
        }
        let mut changed = 0;
        let mut failures = 0;
        for (index, row) in rows.into_iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            let book = Book {
                id: row.book,
                path: row.path,
                name: row.name,
            };
            ctx.message(format!(
                "PDF {} ({}/{}), {changed} replaced",
                book.id,
                index + 1,
                total
            ));
            if let Err(error) = self.recover(&book, ctx, index, total, &mut changed) {
                failures += 1;
                tracing::warn!(book=book.id,%error,"Sparse OCR recovery failed");
            }
            ctx.progress((index + 1) as f64 / total as f64);
        }
        if changed > 0 {
            let state = self.state.upgrade().ok_or("server shutting down")?;
            state.queue().add(
                None,
                analysis_job::TextAnalysis {
                    metadata_db: self.db,
                    book_path: self.config.library,
                    cache_directory: self.config.cache_dir,
                },
                false,
            );
        }
        let message = format!("{changed} PDFs replaced, {failures} errors ({total} selected PDFs)");
        if failures > 0 {
            return Err(message);
        }
        ctx.message(message);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_complete_diverse_substantial_recovery() {
        let mut d = Document {
            markdown_html: "<p>repeated garbage</p>".repeat(500),
            page_count: 4,
            pages_routed_to_ocr: 4,
            processing_time_ms: 0,
        };
        assert!(!improves(12, 4, &d));
        d.markdown_html = (0..500u32)
            .map(|i| format!("word{} ", char::from_u32(0x4e00 + i).unwrap()))
            .collect();
        assert!(!improves(12, 5, &d));
        assert!(!improves(300, 4, &d));
        assert!(improves(200, 4, &d));
    }
}
