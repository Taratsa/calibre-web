//! RF-DETR-Medium photograph detector for scanned historic newspaper pages.
//!
//! Rust port of `predict.py` from
//! `small-models-for-glam/historic-newspaper-photo-detector-rfdetr`:
//! 896x896 bilinear resize, ImageNet normalisation, sigmoid-max scoring, and the
//! archival guardrails (score / size / aspect filters, blank-area rejection, NMS,
//! container suppression).
//!
//! Execution provider: CPU by default. Enable the `cuda` feature for the CUDA EP
//! (needs CUDA and cuDNN 9 at runtime). Use [`Detector::new_cpu`] or
//! [`Detector::new_cuda`] to choose explicitly.

use anyhow::{Context, Result};
use image::{imageops::FilterType, GrayImage, RgbImage};
use ndarray::Array4;
use ort::{session::Session, value::Tensor};
use std::path::Path;

pub const INPUT_SIZE: u32 = 896;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

/// A detected photograph: `(x1, y1, x2, y2)` in original page pixels, plus score.
pub type Detection = (f32, f32, f32, f32, f32);

/// Post-processing thresholds, defaults matching `predict.py`.
#[derive(Debug, Clone)]
pub struct Guardrails {
    pub score_thresh: f32,
    pub nms_iou: f32,
    pub container_ioa: f32,
    pub min_side_px: f32,
    pub min_area_frac: f32,
    pub max_aspect: f32,
    pub full_page_area_frac: f32,
    pub full_page_min_conf: f32,
    pub blank_area_frac: f32,
    pub blank_max_conf: f32,
    pub blank_white_frac: f32,
    pub max_dets: usize,
}

impl Guardrails {
    pub fn with_threshold(score_thresh: f32) -> Self {
        Self {
            score_thresh,
            nms_iou: 0.60,
            container_ioa: 0.85,
            min_side_px: 16.0,
            min_area_frac: 0.0004,
            max_aspect: 12.0,
            full_page_area_frac: 0.85,
            full_page_min_conf: 0.80,
            blank_area_frac: 0.65,
            blank_max_conf: 0.65,
            blank_white_frac: 0.96,
            max_dets: 40,
        }
    }
}

/// Which execution provider the session was built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Cpu,
    Cuda,
}

pub struct Detector {
    session: Session,
    provider: Provider,
}

impl Detector {
    /// CPU execution provider. Always available.
    pub fn new_cpu(onnx: impl AsRef<Path>) -> Result<Self> {
        let env = ort::init().build()?;
        let session = Session::builder(&env)?
            .commit_from_file(onnx.as_ref())
            .with_context(|| format!("loading {}", onnx.as_ref().display()))?;
        Ok(Self { session, provider: Provider::Cpu })
    }

    /// CPU sessions on an environment the process already owns (ONNX Runtime allows one per process), with
    /// `threads` intra-op threads so a background scan leaves cores to the web loop.
    pub fn with_environment(
        environment: &ort::environment::Environment,
        onnx: impl AsRef<Path>,
        threads: usize,
    ) -> Result<Self> {
        let session = Session::builder(environment)?
            .with_intra_threads(threads.max(1))
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
            .commit_from_file(onnx.as_ref())
            .with_context(|| format!("loading {}", onnx.as_ref().display()))?;
        Ok(Self { session, provider: Provider::Cpu })
    }

    /// CUDA execution provider. Requires the `cuda` feature and cuDNN 9 at runtime.
    /// Fails loudly if CUDA cannot be registered; it does not fall back to CPU.
    #[cfg(feature = "cuda")]
    pub fn new_cuda(onnx: impl AsRef<Path>) -> Result<Self> {
        use ort::ep;
        let env = ort::init()
            .with_execution_providers([ep::CUDA::default().build().error_on_failure()])
            .build()?;
        let session = Session::builder(&env)?
            .commit_from_file(onnx.as_ref())
            .with_context(|| format!("loading {} on CUDA", onnx.as_ref().display()))?;
        Ok(Self { session, provider: Provider::Cuda })
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// Run the detector on a page. `threshold` matches `--threshold` in `predict.py`.
    pub fn detect(&mut self, page: &RgbImage, threshold: f32) -> Result<Vec<Detection>> {
        let (pw, ph) = page.dimensions();
        let resized = image::imageops::resize(page, INPUT_SIZE, INPUT_SIZE, FilterType::Triangle);
        let n = INPUT_SIZE as usize;
        let mut input = Array4::<f32>::zeros((1, 3, n, n));
        for (x, y, p) in resized.enumerate_pixels() {
            for c in 0..3 {
                input[[0, c, y as usize, x as usize]] = (p[c] as f32 / 255.0 - MEAN[c]) / STD[c];
            }
        }
        let (data, _) = input.into_raw_vec_and_offset();
        let tensor = Tensor::from_array((vec![1i64, 3, n as i64, n as i64], data))?;
        let outputs = self.session.run(ort::inputs![tensor])?;

        // Output order is detected by the last dim: boxes [1,Q,4], logits [1,Q,C].
        let (a_shape, a_data) = outputs[0].try_extract_tensor::<f32>()?;
        let (b_shape, b_data) = outputs[1].try_extract_tensor::<f32>()?;
        let (logits, boxes, lshape): (Vec<f32>, Vec<f32>, Vec<i64>) =
            if a_shape[a_shape.len() - 1] == 4 {
                (b_data.to_vec(), a_data.to_vec(), b_shape.iter().copied().collect())
            } else {
                (a_data.to_vec(), b_data.to_vec(), a_shape.iter().copied().collect())
            };
        let q = lshape[1] as usize;
        let c = lshape[2] as usize;
        let floor = (threshold * 0.5).max(0.05);

        let mut raw: Vec<Detection> = Vec::new();
        for i in 0..q {
            let best = (0..c).map(|k| logits[i * c + k]).fold(f32::MIN, f32::max);
            let score = 1.0 / (1.0 + (-best).exp());
            if score < floor {
                continue;
            }
            let (cx, cy, bw, bh) = (
                boxes[i * 4] * pw as f32,
                boxes[i * 4 + 1] * ph as f32,
                boxes[i * 4 + 2] * pw as f32,
                boxes[i * 4 + 3] * ph as f32,
            );
            raw.push((cx - bw / 2.0, cy - bh / 2.0, cx + bw / 2.0, cy + bh / 2.0, score));
        }

        let gray: GrayImage = image::DynamicImage::ImageRgb8(page.clone()).to_luma8();
        Ok(apply_guardrails(raw, pw as f32, ph as f32, Some(&gray), &Guardrails::with_threshold(threshold)))
    }
}

fn iou(a: &Detection, b: &Detection) -> f32 {
    let ix = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
    let iy = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
    let inter = ix * iy;
    let aa = (a.2 - a.0).max(0.0) * (a.3 - a.1).max(0.0);
    let ab = (b.2 - b.0).max(0.0) * (b.3 - b.1).max(0.0);
    inter / (aa + ab - inter).max(1e-6)
}

/// Deterministic post-processing, matching `apply_photo_guardrails` in `predict.py`.
pub fn apply_guardrails(
    raw: Vec<Detection>,
    pw: f32,
    ph: f32,
    gray: Option<&GrayImage>,
    g: &Guardrails,
) -> Vec<Detection> {
    let page_area = (pw * ph).max(1.0);
    let mut clean: Vec<Detection> = Vec::new();
    for b in raw {
        let x1 = b.0.clamp(0.0, pw);
        let y1 = b.1.clamp(0.0, ph);
        let x2 = b.2.clamp(0.0, pw);
        let y2 = b.3.clamp(0.0, ph);
        let sc = b.4;
        if sc < g.score_thresh {
            continue;
        }
        let (bw, bh) = (x2 - x1, y2 - y1);
        if bw < g.min_side_px || bh < g.min_side_px {
            continue;
        }
        let af = (bw * bh) / page_area;
        if af < g.min_area_frac {
            continue;
        }
        if (bw / bh.max(1e-3)).max(bh / bw.max(1e-3)) > g.max_aspect {
            continue;
        }
        if af > g.full_page_area_frac && sc < g.full_page_min_conf {
            continue;
        }
        if let Some(gi) = gray {
            if af > g.blank_area_frac && sc < g.blank_max_conf {
                let (iw, ih) = gi.dimensions();
                let ix1 = (x1 * iw as f32 / pw) as u32;
                let iy1 = (y1 * ih as f32 / ph) as u32;
                let ix2 = ((x2 * iw as f32 / pw) as u32).min(iw);
                let iy2 = ((y2 * ih as f32 / ph) as u32).min(ih);
                let (mut white, mut total) = (0u64, 0u64);
                for y in iy1..iy2 {
                    for x in ix1..ix2 {
                        total += 1;
                        if gi.get_pixel(x, y)[0] >= 230 {
                            white += 1;
                        }
                    }
                }
                if total > 0 && (white as f32 / total as f32) >= g.blank_white_frac {
                    continue;
                }
            }
        }
        clean.push((x1, y1, x2, y2, sc));
    }
    if clean.len() <= 1 {
        return clean;
    }
    clean.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
    let mut kept: Vec<Detection> = Vec::new();
    let mut sup = vec![false; clean.len()];
    for i in 0..clean.len() {
        if sup[i] {
            continue;
        }
        kept.push(clean[i]);
        for j in i + 1..clean.len() {
            if iou(&clean[i], &clean[j]) >= g.nms_iou {
                sup[j] = true;
            }
        }
    }
    if kept.len() <= 1 {
        kept.truncate(g.max_dets);
        return kept;
    }
    let areas: Vec<f32> = kept.iter().map(|b| (b.2 - b.0) * (b.3 - b.1)).collect();
    let mut drop = vec![false; kept.len()];
    for i in 0..kept.len() {
        let bi = kept[i];
        let ai = areas[i];
        let mut inner = 0;
        for j in 0..kept.len() {
            let bj = kept[j];
            if i == j || areas[j] >= ai * 0.92 {
                continue;
            }
            let inter = (bi.2.min(bj.2) - bi.0.max(bj.0)).max(0.0)
                * (bi.3.min(bj.3) - bi.1.max(bj.1)).max(0.0);
            if inter / areas[j].max(1e-6) >= g.container_ioa {
                if bj.4 >= bi.4 - 0.15 {
                    inner += 1;
                }
                if inter / ai.max(1e-6) >= 0.80 && bj.4 >= bi.4 - 0.05 {
                    drop[i] = true;
                    break;
                }
            }
        }
        if inner >= 2 {
            drop[i] = true;
        }
    }
    kept.into_iter()
        .zip(drop)
        .filter(|(_, d)| !d)
        .map(|(b, _)| b)
        .take(g.max_dets)
        .collect()
}
