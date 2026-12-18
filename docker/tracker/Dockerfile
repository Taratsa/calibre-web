FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends opentracker \
 && rm -rf /var/lib/apt/lists/*
COPY opentracker.conf /etc/opentracker.conf
COPY entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
