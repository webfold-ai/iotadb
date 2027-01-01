"""Private test-only S3 emulator. Use no cloud account or external credentials."""
import hashlib
import json
import logging
import os
import subprocess
import tempfile
from pathlib import Path

import boto3
from moto.server import ThreadedMotoServer
from werkzeug.serving import WSGIRequestHandler
from unittest.mock import patch

logging.getLogger("werkzeug").setLevel(logging.ERROR)
server = ThreadedMotoServer(ip_address="127.0.0.1", port=0, verbose=False)
gets = []
original = WSGIRequestHandler.run_wsgi

def record(request):
    if request.command == "GET":
        gets.append(request.headers.get("Authorization", "").startswith("AWS4-HMAC-SHA256 "))
    return original(request)

server.start()
try:
    host, port = server.get_host_and_port()
    url = f"http://127.0.0.1:{port}"
    client = boto3.client("s3", endpoint_url=url, aws_access_key_id="test-access",
                          aws_secret_access_key="test-secret", region_name="us-east-1")
    client.create_bucket(Bucket="mirror")
    with tempfile.TemporaryDirectory() as isolated:
        env = dict(os.environ, MOTO_URL=url, HF_CLIENT="1", HF_HOME=isolated)
        binary = Path(os.environ["NATIVE_MIRROR"])
        with patch.object(WSGIRequestHandler, "run_wsgi", record):
            subprocess.run(["node", "tests/hub.mjs"], env=env, check=True, timeout=180)
        assert len(gets) == 36 and all(gets), (len(gets), sum(gets))
        print(json.dumps({"signedMirrorGETs": len(gets), "native": hashlib.sha256(binary.read_bytes()).hexdigest()}))
finally:
    server.stop()
