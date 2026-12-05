FROM python:3.12-slim

WORKDIR /app
ENV PYTHONUNBUFFERED=1 PIP_NO_CACHE_DIR=1

COPY pyproject.toml README.md ./
COPY llmcluster ./llmcluster
RUN pip install .

EXPOSE 4000
ENTRYPOINT ["llmcluster", "router"]
CMD ["--site", "/app/site.yaml", "--litellm", "http://litellm:4001", "--host", "0.0.0.0", "--port", "4000"]
