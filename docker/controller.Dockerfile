FROM python:3.12-slim

WORKDIR /app
ENV PYTHONUNBUFFERED=1 PIP_NO_CACHE_DIR=1

COPY pyproject.toml README.md ./
COPY cuttle ./cuttle
RUN pip install .

EXPOSE 8099
ENTRYPOINT ["cuttle", "controller"]
CMD ["--site", "/app/site.yaml", "--host", "0.0.0.0", "--port", "8099"]
