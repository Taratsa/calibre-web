# rfdetr_photo

Historic newspaper photograph detector, Rust port of `predict.py` from
`small-models-for-glam/historic-newspaper-photo-detector-rfdetr` (RF-DETR-Medium, ONNX).

```rust
use rfdetr_photo::Detector;

let mut det = Detector::new_cpu("onnx/rfdetr-medium.onnx")?;   // or Detector::new_cuda(..) with --features cuda
let page = image::open("page.jpg")?.to_rgb8();
for (x1, y1, x2, y2, score) in det.detect(&page, 0.45)? { /* ... */ }
```

- Providers: CPU always; CUDA with `--features cuda` (needs CUDA + cuDNN 9 at runtime).
  `new_cuda` fails instead of silently falling back to CPU.
- Guardrails (`apply_guardrails`) match `predict.py`. Thresholds: 0.45 default; 0.65–0.70 for noisy scans.
- Model file is not bundled. Fetch `onnx/rfdetr-medium.onnx` from the Hub (134 MB).

Licence: the model is Apache-2.0 per the Hub card; this crate is Apache-2.0.
