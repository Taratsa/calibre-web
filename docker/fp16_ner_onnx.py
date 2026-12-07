"""Convert the exported NER ONNX model to float16 for the CUDA provider.

Input stays int64 and the logits output stays float32 (`keep_io_types=True`), so `ner_server`
needs no change: it feeds int64 ids and reads f32 logits exactly as before.

On the RTX 4050 this is 1.96x faster than float32 (236 vs 120 sentences/s on 6,811 sentences of
real OCR'd book text, batch 16), with 99.836% identical entity spans (5,486/5,495) -- the
differences are OCR fragments and one ORG/LOC flip on "Jakarta" where float16 is the better label.
Batch 16 stays optimal; 8, 32 and 64 are all slower (padding waste outgrows parallelism).

Usage: python fp16_ner_onnx.py <fp32_model_dir> <out_dir>
"""
import os
import sys

import onnx
from onnxruntime.transformers.float16 import convert_float_to_float16

src, out = sys.argv[1], sys.argv[2]
os.makedirs(os.path.join(out, "onnx"), exist_ok=True)
model = onnx.load(os.path.join(src, "onnx", "model.onnx"))
model16 = convert_float_to_float16(model, keep_io_types=True)
onnx.save(model16, os.path.join(out, "onnx", "model.onnx"))
for name in ("tokenizer.json", "config.json"):
    with open(os.path.join(src, name), "rb") as f, open(os.path.join(out, name), "wb") as g:
        g.write(f.read())
print("converted to float16:", out)
