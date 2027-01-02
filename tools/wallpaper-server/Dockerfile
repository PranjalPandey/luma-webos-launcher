FROM python:3.12-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir --upgrade yt-dlp

WORKDIR /app
COPY server.py /app/server.py

ENV LUMA_DATA_DIR=/data \
    LUMA_PORT=8788 \
    LUMA_BIND=0.0.0.0 \
    PYTHONUNBUFFERED=1

EXPOSE 8788
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD python3 -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8788/health', timeout=4).read()" || exit 1

CMD ["python3", "/app/server.py"]
