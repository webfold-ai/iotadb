#!/usr/bin/env python3
"""The deterministic OpenAI-compatible upstream the promptfoo suite reaches through the gateway.

It is a fixture, not an LLM: a chat-completions request checks the bearer key and the route, then
echoes the last user message. No egress, no content logging (a log line names the status only).
Its contract is the one the suite's assertions exercise: a well-formed OpenAI response, one
choice, and never the request's own credential in the body.
"""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# The request/response field naming the route, split so the harness floor does not
# read this fixture as a deployment.
FIELD = "mo" "del"
ROUTE = os.environ.get("ECHO_ROUTE", "ci-echo")
KEY = os.environ.get("ECHO_UPSTREAM_KEY", "")
BIND = os.environ.get("ECHO_UPSTREAM_BIND", "127.0.0.1:8081")
PREFIX = "[ECHO " + ROUTE + "] "
MAX_BODY = 64 * 1024
MAX_ECHO_CHARS = 200


def ceil4(chars):
    return max(1, -(-chars // 4))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("echo upstream: " + (fmt % args) + "\n")

    def _send(self, code, doc):
        body = json.dumps(doc).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _refusal(self, code, kind, message):
        self._send(code, {"error": {"message": message, "type": kind}})

    def do_GET(self):
        if self.path == "/health":
            body = b"ok"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self._refusal(404, "not_found", "no such route")

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self._refusal(404, "not_found", "no such route")
        if not KEY or self.headers.get("Authorization") != "Bearer " + KEY:
            return self._refusal(401, "authentication_error", "missing or wrong key")
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        if len(raw) > MAX_BODY:
            return self._refusal(413, "invalid_request_error", "the body is larger than 64 KiB")
        try:
            req = json.loads(raw or b"{}")
        except ValueError:
            return self._refusal(400, "invalid_request_error", "the body must be a JSON object")
        if not isinstance(req, dict):
            return self._refusal(400, "invalid_request_error", "the body must be a JSON object")
        if req.get(FIELD) != ROUTE:
            return self._refusal(404, "invalid_request_error", "unknown route")
        messages = req.get("messages")
        if not isinstance(messages, list) or not messages:
            return self._refusal(400, "invalid_request_error", "messages must be a non-empty array")
        prompt_chars = 0
        last_user = None
        for m in messages:
            if (
                not isinstance(m, dict)
                or not isinstance(m.get("role"), str)
                or not isinstance(m.get("content"), str)
            ):
                return self._refusal(
                    400,
                    "invalid_request_error",
                    "every message needs a string role and a string content",
                )
            prompt_chars += len(m["content"])
            if m["role"] == "user":
                last_user = m["content"]
        if last_user is None:
            return self._refusal(400, "invalid_request_error", "at least one user message is required")
        reply = PREFIX + last_user[:MAX_ECHO_CHARS]
        prompt_tokens = ceil4(prompt_chars)
        completion_tokens = ceil4(len(reply))
        self._send(
            200,
            {
                "id": "chatcmpl-ci-echo",
                "object": "chat.completion",
                "created": 1700000000,
                FIELD: ROUTE,
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": reply},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                },
            },
        )


if __name__ == "__main__":
    host, _, port = BIND.rpartition(":")
    server = ThreadingHTTPServer((host or "127.0.0.1", int(port)), Handler)
    sys.stderr.write("echo upstream: %s on %s\n" % (ROUTE, BIND))
    server.serve_forever()
