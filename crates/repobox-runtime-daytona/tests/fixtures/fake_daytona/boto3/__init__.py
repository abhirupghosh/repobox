"""Minimal fake of `boto3`'s S3 client, backed by an in-memory bucket.

The bucket is built from `DAYTONA_FAKE_R2_OBJECTS`, a JSON object mapping key
to body, so one environment variable describes a whole published dump — and a
test can publish a *broken* one, which is the only interesting case. The dump
body itself is generated from `DAYTONA_FAKE_R2_DUMP_BYTES` so a multi-chunk
stream is exercised without a fixture file in the repository.

Two behaviours are baked in rather than left to a call site:

1. a missing key raises a `ClientError`-shaped exception carrying
   `response["Error"]["Code"] == "NoSuchKey"`, because the sidecar classifies
   absence by type and code and never by substring;
2. `get_object` returns a `Body` with a chunked `read(n)`, because the sidecar
   must stream a dump it cannot hold in memory.
"""
from __future__ import annotations

import io
import json
import os


class ClientError(Exception):
    def __init__(self, response, operation_name="GetObject"):
        super().__init__(str(response))
        self.response = response
        self.operation_name = operation_name


def _objects() -> dict:
    raw = os.environ.get("DAYTONA_FAKE_R2_OBJECTS", "{}")
    loaded = json.loads(raw)
    bodies = {}
    for key, value in loaded.items():
        if isinstance(value, str) and value.startswith("@bytes:"):
            # `@bytes:<n>:<fill>` — a generated body, so a test can publish a
            # dump larger than one read chunk without committing a blob.
            _, count, fill = value.split(":", 2)
            bodies[key] = (fill.encode("utf-8") * int(count))[: int(count)]
        elif isinstance(value, str):
            bodies[key] = value.encode("utf-8")
        else:
            bodies[key] = json.dumps(value).encode("utf-8")
    return bodies


class _Client:
    def __init__(self, **config):
        assert config.get("endpoint_url"), "R2 requires an explicit endpoint"
        assert config.get("aws_access_key_id"), "the credential is never implicit"
        assert config.get("aws_secret_access_key"), "the credential is never implicit"
        assert config.get("region_name") == "auto", "R2's region is `auto`"
        self.config = config

    def get_object(self, Bucket, Key):  # noqa: N803 - boto3's own spelling
        if os.environ.get("DAYTONA_FAKE_R2_FAIL") == Key:
            raise ClientError(
                {
                    "Error": {"Code": "InternalError"},
                    "ResponseMetadata": {"HTTPStatusCode": 500},
                }
            )
        bodies = _objects()
        if Key not in bodies:
            raise ClientError(
                {
                    "Error": {"Code": "NoSuchKey"},
                    "ResponseMetadata": {"HTTPStatusCode": 404},
                }
            )
        return {"Body": io.BytesIO(bodies[Key]), "Bucket": Bucket}


def client(service, **config):
    assert service == "s3", "the dump lives in an S3-compatible bucket"
    return _Client(**config)
