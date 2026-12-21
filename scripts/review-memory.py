#!/usr/bin/env python3
"""Build a /review/v1 request for the current checkout. Never emit review text."""
import argparse
import json
import re
import subprocess
import sys


def repository():
    origin = subprocess.check_output(
        ["git", "remote", "get-url", "origin"], text=True
    ).strip()
    match = re.fullmatch(
        r"(?:https://github\.com/|ssh://git@github\.com/|git@github\.com:)"
        r"([\w.-]+/[\w.-]+?)(?:\.git)?", origin, re.ASCII | re.IGNORECASE
    )
    if not match or any(x in (".", "..") for x in match[1].split("/")):
        sys.exit("Expected a GitHub origin without credentials")
    return match[1].lower()


def record(repo, comment):
    # gh handles authentication. Only these fields leave the forge client.
    if comment == "-":
        row = json.load(sys.stdin)
    elif re.fullmatch(r"[1-9][0-9]*", comment):
        row = json.loads(subprocess.check_output([
            "gh", "api", f"repos/{repo}/pulls/comments/{comment}", "--jq",
            "{id,path,commit_id,created_at,html_url,login:.user.login}"
        ]))
        if row["id"] != int(comment):
            sys.exit("Unexpected review comment")
    else:
        sys.exit("Expected a numeric comment ID or - for projected JSON")
    url = row["html_url"]
    source = re.fullmatch(
        rf"https://github\.com/{re.escape(repo)}/pull/([1-9][0-9]*)#discussion_r{int(row['id'])}",
        url, re.IGNORECASE
    )
    if not source:
        sys.exit("Review source does not match this checkout")
    return {"op": "record", "review": {
        "repo": "github.com/" + repo, "pr": int(source[1]), "file": row["path"],
        "reviewer": row["login"].lower(), "date": row["created_at"],
        "revision": row["commit_id"], "comment": row["id"], "source_url": url.lower()
    }}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workspace")
    parser.add_argument("page")
    sub = parser.add_subparsers(dest="op", required=True)
    sub.add_parser("record").add_argument("comment")
    for name in ("recall", "expertise"):
        query = sub.add_parser(name)
        query.add_argument("--file")
        query.add_argument("--pr", type=int)
    args = parser.parse_args()
    repo = repository()
    if args.op == "record":
        action = record(repo, args.comment)
    else:
        action = {"op": args.op, "repo": "github.com/" + repo, "file": args.file, "pr": args.pr}
    print(json.dumps({"workspace": args.workspace, "page": args.page, "action": action}))


if __name__ == "__main__":
    main()
