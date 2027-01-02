//! Does a rewritten PDF still show what the original showed? Checked before an original is replaced: every page is
//! rendered small from both files and compared tile by tile, and the text layer (`pdftotext`) must survive.

use anyhow::{Context, Result, bail};
use image::RgbImage;
use std::collections::HashMap;
use std::io::BufReader;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

/// Longer page edge of the compared renderings, and the side of the compared squares.
const EDGE_PX: u32 = 600;
const TILE_PX: u32 = 24;
/// Largest mean grey-level difference (of 255) any tile may have. Downsampling a scan stays far below it; a page or
/// picture that went blank or missing is far above it.
const MAX_TILE_DIFFERENCE: f64 = 40.0;
/// Share of the original's characters that must still be extractable, per document and per page with real text.
const MIN_TEXT_KEPT: f64 = 0.98;
const MIN_PAGE_TEXT_KEPT: f64 = 0.90;
const PAGE_TEXT_CHARS: usize = 100;
/// A damaged file must not hold the task queue: both helper programs run under `timeout`.
const RENDER_SECONDS: &str = "3600";
const TEXT_SECONDS: &str = "600";

pub(crate) fn same_content(
    original: &Path,
    rewritten: &Path,
    pages: i64,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    same_text(original, rewritten)
        .and_then(|()| same_pages(original, rewritten, pages, cancelled))
        .map_err(|error| format!("{error:#}"))
}

struct Renderer {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Renderer {
    fn start(pdf: &Path, pages: i64) -> Result<Self> {
        // The compression thread's lowered priority is inherited.
        let mut child = Command::new("timeout")
            .arg(RENDER_SECONDS)
            .arg(crate::pdf_renderer::program())
            .arg(pdf)
            .args(["1".to_owned(), pages.to_string(), EDGE_PX.to_string()])
            .stdout(Stdio::piped())
            .spawn()
            .context("running pdf_render")?;
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self { child, output })
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn same_pages(
    original: &Path,
    rewritten: &Path,
    pages: i64,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut before = Renderer::start(original, pages)?;
    let mut after = Renderer::start(rewritten, pages)?;
    for page in 1..=pages {
        if cancelled() {
            bail!("cancelled");
        }
        let left = crate::gallery_scan::read_ppm(&mut before.output)
            .with_context(|| format!("cannot render page {page} of the original"))?;
        let right = crate::gallery_scan::read_ppm(&mut after.output)
            .with_context(|| format!("page {page} of the compressed file does not render"))?;
        let difference =
            worst_tile(&left, &right).with_context(|| format!("page {page} changed its shape"))?;
        if difference > MAX_TILE_DIFFERENCE {
            bail!("page {page} looks different after compression (difference {difference:.0})");
        }
    }
    Ok(())
}

/// The largest mean absolute grey difference over the tiles of two equally sized pages (rounding may differ by 1 px).
fn worst_tile(left: &RgbImage, right: &RgbImage) -> Option<f64> {
    if left.width().abs_diff(right.width()) > 1 || left.height().abs_diff(right.height()) > 1 {
        return None;
    }
    let width = left.width().min(right.width());
    let height = left.height().min(right.height());
    let grey = |image: &RgbImage, x, y| {
        let [r, g, b] = image.get_pixel(x, y).0;
        (i32::from(r) * 30 + i32::from(g) * 59 + i32::from(b) * 11) / 100
    };
    let mut worst = 0.0_f64;
    for top in (0..height).step_by(TILE_PX as usize) {
        for start in (0..width).step_by(TILE_PX as usize) {
            let (mut total, mut count) = (0u64, 0u64);
            for y in top..(top + TILE_PX).min(height) {
                for x in start..(start + TILE_PX).min(width) {
                    total += u64::from(grey(left, x, y).abs_diff(grey(right, x, y)));
                    count += 1;
                }
            }
            worst = worst.max(total as f64 / count.max(1) as f64);
        }
    }
    Some(worst)
}

fn page_texts(pdf: &Path) -> Result<Vec<String>> {
    let output = Command::new("timeout")
        .args([TEXT_SECONDS, "pdftotext", "-q", "-enc", "UTF-8"])
        .arg(pdf)
        .arg("-")
        .stderr(Stdio::null())
        .output()
        .context("running pdftotext")?;
    if !output.status.success() {
        bail!("pdftotext cannot read {}", pdf.display());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\u{c}')
        .map(str::to_owned)
        .collect())
}

/// `(characters of `before`, how many of them `after` still has)`, ignoring white space and order.
fn kept(before: &str, after: &str) -> (usize, usize) {
    let mut left: HashMap<char, usize> = HashMap::new();
    for character in after.chars().filter(|c| !c.is_whitespace()) {
        *left.entry(character).or_default() += 1;
    }
    let (mut total, mut found) = (0, 0);
    for character in before.chars().filter(|c| !c.is_whitespace()) {
        total += 1;
        if let Some(count) = left.get_mut(&character)
            && *count > 0
        {
            *count -= 1;
            found += 1;
        }
    }
    (total, found)
}

fn same_text(original: &Path, rewritten: &Path) -> Result<()> {
    compare_text(&page_texts(original)?, &page_texts(rewritten)?)
}

fn compare_text(before: &[String], after: &[String]) -> Result<()> {
    let (mut total, mut found) = (0, 0);
    for (index, page) in before.iter().enumerate() {
        let (count, survived) = kept(page, after.get(index).map_or("", String::as_str));
        if count >= PAGE_TEXT_CHARS && (survived as f64) < count as f64 * MIN_PAGE_TEXT_KEPT {
            bail!("the text of page {} did not survive compression", index + 1);
        }
        total += count;
        found += survived;
    }
    if (found as f64) < total as f64 * MIN_TEXT_KEPT {
        bail!("the text layer did not survive compression ({found} of {total} characters)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blanked_picture_is_seen_but_soft_edges_pass() {
        let page = RgbImage::from_fn(200, 300, |x, y| {
            image::Rgb([if (x / 4 + y / 4) % 2 == 0 { 40 } else { 220 }; 3])
        });
        let mut soft = page.clone();
        soft.pixels_mut()
            .for_each(|p| p.0 = p.0.map(|v| v.saturating_add(12)));
        assert!(worst_tile(&page, &soft).unwrap() < MAX_TILE_DIFFERENCE);
        let mut holed = page.clone();
        for y in 100..160 {
            for x in 50..110 {
                holed.put_pixel(x, y, image::Rgb([255; 3]));
            }
        }
        assert!(worst_tile(&page, &holed).unwrap() > MAX_TILE_DIFFERENCE);
        assert!(worst_tile(&page, &RgbImage::new(300, 200)).is_none());
    }

    #[test]
    fn lost_text_is_refused() {
        let text = "Rapport over de toestand van de spoorwegen in Nederlandsch-Indie. ".repeat(4);
        let pages = vec![text.clone(), text.clone()];
        assert!(compare_text(&pages, &pages).is_ok());
        assert!(compare_text(&pages, &[text, String::new()]).is_err());
        assert!(compare_text(&[String::new()], &[String::new()]).is_ok());
    }
}
