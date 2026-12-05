FROM python:3.12-slim

WORKDIR /app
ENV PYTHONUNBUFFERED=1 PIP_NO_CACHE_DIR=1

COPY pyproject.toml README.md ./
COPY llmcluster ./llmcluster
RUN pip install .

EXPOSE 8099
ENTRYPOINT ["llmcluster", "controller"]
CMD ["--site", "/app/site.yaml", "--host", "0.0.0.0", "--port", "8099"]
