# syntax=docker/dockerfile:1

ARG PYTHON_VERSION=3.15
# The export tools in the `models` stage need wheels for torch/onnxruntime, which the runtime Python does not have yet;
# that stage runs only at build time and copies plain files out, so its interpreter need not match the app's.
ARG MODELS_PYTHON_VERSION=3.12

# Trixie, not bookworm: the forge binary needs glibc 2.38 (bookworm has 2.36) and the runtime stage is trixie anyway, so the
# backend now links the same libc it runs against.
# Docker Hub has no `rust:1.101.0` image yet, so the newest published one only supplies rustup and 1.101.0 is installed
# below. Go back to `rust:1.101.0-trixie` (and drop that RUN) once it is published.
FROM rust:1.100.1-trixie AS builder

ARG BUILD_DATE
ARG VERSION
ARG CALIBREWEB_RELEASE
LABEL maintainer="notdriz"

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    curl \
    ca-certificates \
    pkg-config \
    cmake \
    && rm -rf /var/lib/apt/lists/*

RUN rustup toolchain install 1.101.0 --profile minimal && rustup default 1.101.0

WORKDIR /app/calibre-web
# Cargo config (`-C target-cpu=x86-64-v3` for x86_64 Linux) is read by both `forge build` and plain cargo builds.
COPY .cargo/ /app/calibre-web/.cargo/
COPY rust/ /app/calibre-web/rust/
# Cargo decides what to rebuild from mtimes, and the copied sources can come out OLDER than the artifacts kept in the
# target cache mount below (a git checkout or archive gives them older timestamps). That silently shipped a binary
# without the newest modules: /entities/run answered 404 while the source had it. Normalize every input's mtime so
# cargo fingerprints the current tree.
RUN find /app/calibre-web/rust -type f -exec touch {} +
# The registry and target dir live in BuildKit cache mounts, so a source change recompiles only the crates that moved.
# Incremental compilation lives in the target cache and cut a one-line rebuild to 28 s (from 122 s); all three local
# crates still rebuild, but unchanged work is reused. A first build after switching costs ~2 min more and the binary is
# ~1 MiB larger. The binary is copied out because a cache mount is not part of the layer. `--locked` still pins every
# dependency.
ENV CARGO_INCREMENTAL=1
# Forge (https://github.com/0xtlt/forge, Apache-2.0/MIT): a Rust codegen backend plus a `forge` CLI that wraps Cargo, with a
# content-addressed store of compiled crates. The installer checks the release's SHA-256 and `forge setup` its signature.
# Pinned to the release below; it ships a prebuilt backend for the Rust version in `rust-toolchain.toml`, so bump both
# together. A toolchain without a matching backend silently builds with LLVM.
ARG FORGE_VERSION=v0.3.0
RUN curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/0xtlt/forge/main/install.sh | sh -s -- --version "${FORGE_VERSION}" && \
    ln -s /root/.forge/bin/forge /usr/local/bin/forge && forge --version
# The store (~/.forge/store) is a cache mount like the registry and target dir, so an unchanged crate is never compiled
# twice. `forge build` is `cargo build` with the Forge backend; the flags are Cargo's.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/root/.forge/store,sharing=locked \
    --mount=type=cache,target=/app/calibre-web/rust/backend/target \
    forge +1.101.0 build --release --locked --manifest-path /app/calibre-web/rust/backend/Cargo.toml && \
    cp /app/calibre-web/rust/backend/target/release/taratsa_backend /usr/local/bin/ && \
    cp /app/calibre-web/rust/backend/target/release/ner_server /app/calibre-web/rust/backend/target/release/pdf_render /usr/local/bin/

# PDFium (BSD-3-Clause/Apache-2.0), prebuilt by https://github.com/bblanchon/pdfium-binaries; loaded at run time by
# `pdf_render` only. Bump the release and the checksum together.
FROM rust:1.100.1-trixie AS pdfium
ARG PDFIUM_RELEASE=8244
RUN mkdir /pdfium && cd /pdfium && \
    curl --proto '=https' --tlsv1.2 -fsSL -o pdfium.tgz "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/${PDFIUM_RELEASE}/pdfium-linux-x64.tgz" && \
    echo 'ad5d71bf468039425f6022ddcb1e4e30059dba4f5b72c65a22cd1f9b4d9aff44  pdfium.tgz' | sha256sum -c - && \
    tar xzf pdfium.tgz lib/libpdfium.so

# Model stage: downloads the pinned checkpoints, exports the two emotion RoBERTas to int8 ONNX and verifies every
# result against a SHA-256. torch and transformers live only here; the runtime stage copies the finished files.
#   sentiment/  Horizon-Labs/multilingual-sentiment-small  Apache-2.0  ModernBERT, 3-way sentiment, ships int8 ONNX
#   emotion_id/ StevenLimcorn/indonesian-roberta-base-emotion-classifier  MIT  RoBERTa, EmoT 5 emotions
#   ner/        cahya/bert-base-indonesian-NER via hathappend/cahya-bert-base-indonesian-ner-onnx  MIT  BERT NER, int8
#   rfdetr-medium.onnx  small-models-for-glam/historic-newspaper-photo-detector-rfdetr  Apache-2.0  RF-DETR-Medium, the
#               Galeri photograph detector (134 MB, fp32; `PHOTO_MODEL_PATH` overrides the location)
FROM python:${MODELS_PYTHON_VERSION}-slim-bookworm AS models
ARG SENTIMENT_MODEL_REPO=Horizon-Labs/multilingual-sentiment-small
ARG EMOTION_ID_MODEL_REPO=StevenLimcorn/indonesian-roberta-base-emotion-classifier
ARG EMOTION_EN_MODEL_REPO=SamLowe/roberta-base-go_emotions
ARG NER_MODEL_REPO=hathappend/cahya-bert-base-indonesian-ner-onnx
ARG PHOTO_MODEL_REPO=small-models-for-glam/historic-newspaper-photo-detector-rfdetr
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates && rm -rf /var/lib/apt/lists/*
# Versions as measured: the exported int8 files are pinned by SHA-256 below, so a tool upgrade that changes them
# fails the build instead of moving every book's emotions.
RUN python3 -m venv /export && /export/bin/pip install --no-cache-dir --index-url https://download.pytorch.org/whl/cpu torch==2.15.0 && \
    /export/bin/pip install --no-cache-dir transformers==4.57.1 onnx==1.23.2 onnxscript==0.7.2 onnxruntime==1.32.0
RUN set -e; mkdir -p /models/sentiment/onnx /models/ner/onnx /models/emotion_id /models/emotion_en /raw/emotion_id /raw/emotion_en; \
    get() { curl -fsSL -o "$3" "https://huggingface.co/$1/resolve/main/$2"; }; \
    get "$SENTIMENT_MODEL_REPO" onnx/model_quantized.onnx /models/sentiment/onnx/model_quantized.onnx; \
    get "$SENTIMENT_MODEL_REPO" tokenizer.json /models/sentiment/tokenizer.json; \
    get "$SENTIMENT_MODEL_REPO" config.json /models/sentiment/config.json; \
    get "$NER_MODEL_REPO" onnx/model_quantized.onnx /models/ner/onnx/model_quantized.onnx; \
    get "$NER_MODEL_REPO" tokenizer.json /models/ner/tokenizer.json; \
    get "$NER_MODEL_REPO" config.json /models/ner/config.json; \
    get "$PHOTO_MODEL_REPO" onnx/rfdetr-medium.onnx /models/rfdetr-medium.onnx; \
    for pair in "emotion_id $EMOTION_ID_MODEL_REPO" "emotion_en $EMOTION_EN_MODEL_REPO"; do \
      set -- $pair; \
      for f in model.safetensors tokenizer.json config.json vocab.json merges.txt tokenizer_config.json special_tokens_map.json; do \
        curl -fsSL -o "/raw/$1/$f" "https://huggingface.co/$2/resolve/main/$f" || true; done; \
      cp /raw/$1/tokenizer.json /raw/$1/config.json /models/$1/; \
    done
COPY docker/export_emotion_onnx.py /export_emotion_onnx.py
RUN set -e; /export/bin/python /export_emotion_onnx.py /raw/emotion_id /models/emotion_id; \
    /export/bin/python /export_emotion_onnx.py /raw/emotion_en /models/emotion_en; \
    cd /models && printf '%s\n' \
      'a2b63c00af1dbb19ddbfdf7376fefb9b4abab6f54819de226f9649d367a9b2d9  sentiment/onnx/model_quantized.onnx' \
      'f34b44a6dc8a0eef651bfa10e8325057530152606a69d9c3b6ae02efb1558f0a  sentiment/tokenizer.json' \
      '6ec7630763facc42817d19f5ffcf826feb6d1b2692143227cd388c79806aade4  emotion_id/model_quantized.onnx' \
      '4cae32a9b97d0215cbbf409b1996e541729405dfc13becf37fd3bd08b8ba8991  emotion_id/tokenizer.json' \
      '4cbb063047d0b314c6d8c592c697b5aaa4e1859174055f1be725b98b724b2178  emotion_en/model_quantized.onnx' \
      '90e2336a1cdacffe5d4328ab323aa9e5c33889026e4e4881323bebdeeb0e179d  emotion_en/tokenizer.json' \
      '5b8956e8743f27e4010cde307907aa8d720f5c1013e3be4fec60fa93feab9e23  ner/onnx/model_quantized.onnx' \
      '0a32aac97ad2d4a1fe0652d1db9cc8454f56bceec287808133c050a252c8046b  ner/tokenizer.json' \
      '7a1d2b5d22e8b80da4b405f551746467396351ba153e38bdfda25786d10f0b4a  ner/config.json' \
      'ca407450b3639f42700284d9fec1d0ddc4bd8385a99247d58c48f860227416d4  rfdetr-medium.onnx' | sha256sum -c -
# ONNX Runtime, taken from the wheel that matches the `ort` crate's expectations (the crate loads it at run time).
RUN mkdir -p /ort && cp "$(/export/bin/python -c 'import onnxruntime,os;d=os.path.join(os.path.dirname(onnxruntime.__file__),"capi");print([os.path.join(d,f) for f in os.listdir(d) if f.startswith("libonnxruntime.so.")][0])')" /ort/libonnxruntime.so

FROM debian:trixie-slim AS runtime

ARG BUILD_DATE
ARG VERSION
ARG CALIBREWEB_RELEASE
LABEL build_version="Linuxserver.io version:- ${VERSION} Build-date:- ${BUILD_DATE}"
LABEL maintainer="notdriz"

ENV \
    DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    tini \
    ca-certificates \
    curl \
    libstdc++6 \
    ghostscript \
    poppler-utils \
    tesseract-ocr tesseract-ocr-ind tesseract-ocr-eng tesseract-ocr-nld \
    sqlite3 \
    && rm -rf /var/lib/apt/lists/*

# Rust sentence-tone, emotion and entity models; no Python runtime is present.
COPY --from=models /ort/libonnxruntime.so /usr/local/lib/libonnxruntime.so
COPY --from=models /models /app/calibre-web/assets/sentiment_model
ENV ORT_DYLIB_PATH=/usr/local/lib/libonnxruntime.so
COPY --from=builder /usr/local/bin/taratsa_backend /usr/local/bin/ner_server /usr/local/bin/pdf_render /usr/local/bin/
COPY --from=pdfium /pdfium/lib/libpdfium.so /usr/local/lib/libpdfium.so
COPY rust/backend/assets/ /app/calibre-web/assets/

# Rust backend owns the HTTP surface and binds on the container network; Caddy is the only ingress.
ENV APP_DB_PATH=/config/app.db LISTEN=0.0.0.0:8084 \
    ASSETS_DIR=/app/calibre-web/assets \
    SENTIMENT_MODEL_ROOT=/app/calibre-web/assets/sentiment_model \
    NER_MODEL_ROOT=/app/calibre-web/assets/sentiment_model/ner
COPY frontend/src/data/book-slugs.json /app/calibre-web/book-slugs.json

COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

EXPOSE 8084
VOLUME ["/config"]

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
