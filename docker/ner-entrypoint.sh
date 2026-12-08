#!/bin/sh
# Seed a writable TensorRT engine directory from the baked one, then serve.
#
# The engine is compiled for one GPU architecture (sm89 here) and one TensorRT version, so it is
# shipped ready-made to avoid a ~75 s build on the first request. The copy is writable so that a
# stale engine (driver or TensorRT change) can be rebuilt in place instead of failing the session.
set -e
seed=/opt/ner/trt-engines
run=${NER_TRT_ENGINE_DIR:-/var/tmp/ner-trt}
mkdir -p "$run"
if [ -d "$seed" ]; then
    cp -n "$seed"/* "$run"/ 2>/dev/null || true
fi
exec /usr/local/bin/ner_server
