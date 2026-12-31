//! `pdf_render <pdf> <first> <last> <max-edge> [max-dpi]`: PDF pages as binary PPM (P6) frames on stdout.
//!
//! PDFium runs in this process, not in the backend, so a PDF that crashes it takes down only the renderer. Each page's
//! longer side is `max-edge` pixels, or less when `max-dpi` is given and reached first. Writing blocks while the reader
//! is busy, which keeps one page in memory. `PDFIUM_LIB` overrides the library location.

use std::io::Write;

use anyhow::{Context, Result, bail};
use pdfium_render::prelude::*;

const DEFAULT_LIBRARY: &str = "/usr/local/lib/libpdfium.so";

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [path, first, last, edge, rest @ ..] = args.as_slice() else {
        bail!("usage: pdf_render <pdf> <first> <last> <max-edge> [max-dpi]");
    };
    let number = |value: &std::ffi::OsString| -> Result<f32> {
        value
            .to_str()
            .and_then(|text| text.parse::<f32>().ok())
            .filter(|number| *number >= 1.0)
            .with_context(|| format!("bad number {value:?}"))
    };
    let (first, last, edge) = (number(first)? as i32, number(last)? as i32, number(edge)?);
    let max_scale = rest.first().map(number).transpose()?.map(|dpi| dpi / 72.0);

    let library = std::env::var_os("PDFIUM_LIB").unwrap_or_else(|| DEFAULT_LIBRARY.into());
    let pdfium = Pdfium::new(Pdfium::bind_to_library(&library).context("loading PDFium")?);
    let document = pdfium
        .load_pdf_from_file(path, None)
        .context("opening PDF")?;
    let mut output = std::io::stdout().lock();
    let mut rgb = Vec::new();
    for number in first..=last {
        let page = document
            .pages()
            .get(number - 1)
            .with_context(|| format!("loading page {number}"))?;
        let (width, height) = (page.width().value, page.height().value);
        if width <= 0.0 || height <= 0.0 {
            bail!("page {number} has no area");
        }
        let fit = edge / width.max(height);
        let scale = max_scale.map_or(fit, |cap| fit.min(cap));
        let pixels = |points: f32| (points * scale).round().clamp(1.0, edge) as i32;
        let config = PdfRenderConfig::new().set_fixed_size(pixels(width), pixels(height));
        let bitmap = page
            .render_with_config(&config)
            .with_context(|| format!("rendering page {number}"))?;
        rgb.clear();
        for pixel in bitmap.as_rgba_bytes().as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
        }
        write!(output, "P6\n{} {}\n255\n", bitmap.width(), bitmap.height())?;
        output.write_all(&rgb)?;
        output.flush()?;
    }
    Ok(())
}
