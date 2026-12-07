"""Export treamyracle/indobert-ner-gold to F32 ONNX for pustaka-ner.

Inputs: input_ids, attention_mask, token_type_ids (int64, dynamic batch/seq). Output: logits [batch, seq, 39].
Run with transformers 4.57.1, torch 2.15.0 (CPU), onnx 1.23.2 against a local copy of the HuggingFace repo.
Usage: python export_ner_onnx.py <hf_model_dir> <out_dir>
Writes <out_dir>/onnx/model.onnx, tokenizer.json and config.json.
"""
import os
import shutil
import sys

import torch
from transformers import AutoModelForTokenClassification, AutoTokenizer

src, out = sys.argv[1], sys.argv[2]
os.makedirs(os.path.join(out, "onnx"), exist_ok=True)
tok = AutoTokenizer.from_pretrained(src)
model = AutoModelForTokenClassification.from_pretrained(src).eval()
enc = tok("Presiden Joko Widodo meninjau pembangunan Istana Negara di Jakarta.", return_tensors="pt")
token_types = torch.zeros_like(enc["input_ids"])
torch.onnx.export(
    model,
    (enc["input_ids"], enc["attention_mask"], token_types),
    os.path.join(out, "onnx", "model.onnx"),
    input_names=["input_ids", "attention_mask", "token_type_ids"],
    output_names=["logits"],
    dynamic_axes={k: {0: "batch", 1: "seq"} for k in ["input_ids", "attention_mask", "token_type_ids", "logits"]},
    opset_version=17,
    do_constant_folding=True,
    dynamo=False,
)
shutil.copy(os.path.join(src, "tokenizer.json"), out)
shutil.copy(os.path.join(src, "config.json"), out)
print("exported", out)
