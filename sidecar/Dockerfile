# Pin the base image to a specific digest (NOT :latest) for reproducible builds.
# Resolved 2026-08-05: ghcr.io/d4vinci/scrapling:latest ->
#   sha256:1add316e8f347aee3290ee448eff5c7591cbf12341bf160261cdd9a0c3965524
FROM ghcr.io/d4vinci/scrapling@sha256:1add316e8f347aee3290ee448eff5c7591cbf12341bf160261cdd9a0c3965524

WORKDIR /app

# Install FastAPI + uvicorn using uv (pre-installed in Scrapling image).
# Production image: no [dev] extras (no pytest/ruff/pyright).
COPY pyproject.toml ./
RUN uv pip install --system .

# Copy application code only (tests are not shipped in the image)
COPY app/ ./app/

# Provider policy is owned by the image, not the request. Secure mode refuses
# to start unless HIRAETH_SIDECAR_TOKEN is set and these manifests are present.
COPY manifests/ ./manifests/
ENV HIRAETH_PROVIDER_MANIFESTS_DIR=/app/manifests
ENV HIRAETH_SIDECAR_REQUIRE_SECURE=1

# Run as a non-root user
RUN useradd -m appuser \
  && chown -R appuser:appuser /app/app /app/manifests

# The Scrapling base image keeps its browser builds under root's cache, which
# appuser cannot traverse (/root is 0700). Grant directory traversal on /root and
# read/execute on the browser tree; without this every StealthyFetcher call dies
# with "Executable doesn't exist".
ENV PLAYWRIGHT_BROWSERS_PATH=/root/.cache/ms-playwright
RUN chmod a+X /root \
  && chmod -R a+rX /root/.cache/ms-playwright

USER appuser

EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD python3 -c "import urllib.request; urllib.request.urlopen('http://localhost:8000/health/')"

ENTRYPOINT []
CMD ["uvicorn", "app.main:app", "--host", "0.0.0.0", "--port", "8000"]
