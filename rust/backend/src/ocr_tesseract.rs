use super::{Progress, Streamed};
use std::{io, path::Path, process::Command, sync::Mutex, time::Instant};

static LOCAL: Mutex<()> = Mutex::new(());

fn run(command: &mut Command) -> io::Result<String> {
    let output = command
        .env("LC_ALL", "C")
        .env("OMP_THREAD_LIMIT", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{:?}: {}",
            command.get_args().nth(2),
            output.status
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

pub(super) fn extract(
    pdf: &Path,
    languages: &str,
    progress: Option<Progress<'_>>,
) -> io::Result<Streamed> {
    let _lock = LOCAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let started = Instant::now();
    let pdf = pdf.canonicalize()?;
    let info = run(Command::new("timeout")
        .args(["-k5", "30", "pdfinfo"])
        .arg(&pdf))?;
    let total = info
        .lines()
        .find_map(|line| line.strip_prefix("Pages:")?.trim().parse::<i64>().ok())
        .filter(|n| (1..=10_000).contains(n))
        .ok_or_else(|| io::Error::other("invalid PDF page count"))?;
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("page.ppm");
    let renderer = crate::pdf_renderer::program();
    let mut content = String::new();
    for page in 1..=total {
        let number = page.to_string();
        let status = Command::new("timeout")
            .args(["-k5", "60"])
            .arg(&renderer)
            .arg(&pdf)
            .args([&number, &number, "3000"])
            .stdout(std::fs::File::create(&image)?)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "pdf_render failed on page {page}: {status}"
            )));
        }
        let text = run(Command::new("timeout")
            .args(["-k5", "120", "tesseract"])
            .arg(&image)
            .args(["stdout", "-l", languages]))?;
        std::fs::remove_file(&image)?;
        for paragraph in text.split("\n\n").map(str::trim).filter(|s| !s.is_empty()) {
            content.push_str("<p data-ocr-engine=\"tesseract\">");
            for ch in paragraph.chars() {
                match ch {
                    '<' => content.push_str("&lt;"),
                    '>' => content.push_str("&gt;"),
                    '&' => content.push_str("&amp;"),
                    _ => content.push(ch),
                }
            }
            content.push_str("</p>\n");
        }
        if content.len() > 64 * 1024 * 1024 {
            return Err(io::Error::other("local OCR exceeds 64 MiB"));
        }
        if let Some(report) = progress {
            report(page as u64, total as u64);
        }
    }
    if content.is_empty() {
        return Err(io::Error::other("no text recognized"));
    }
    Ok(Streamed {
        content,
        page_count: total,
        pages_routed_to_ocr: total,
        elapsed_ms: started.elapsed().as_millis() as i64,
    })
}
