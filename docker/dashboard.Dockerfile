FROM python:3.12-slim

WORKDIR /app
ENV PYTHONUNBUFFERED=1 PIP_NO_CACHE_DIR=1

COPY pyproject.toml README.md ./
COPY llmcluster ./llmcluster
RUN pip install .

EXPOSE 8080
ENTRYPOINT ["llmcluster", "dashboard"]
CMD ["--site", "/app/site.yaml", "--controller-url", "http://llmcluster-controller:8099", "--litellm-url", "http://router:4000", "--router-url", "http://router:4000", "--host", "0.0.0.0", "--port", "8080"]
