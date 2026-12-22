#!/usr/bin/env python3
"""将仓库 README.md 中的相对路径转换为 GitHub 绝对链接，并同步到 Docker Hub Overview。"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

RAW_BASE = "https://raw.githubusercontent.com/{repo}/{ref}/"
BLOB_BASE = "https://github.com/{repo}/blob/{ref}/"
MAX_BYTES = 25_000


def rewrite_readme(text: str, repo: str, ref: str = "main") -> str:
    raw = RAW_BASE.format(repo=repo, ref=ref)
    blob = BLOB_BASE.format(repo=repo, ref=ref)

    # Markdown 图片：![alt](docs/images/...) -> raw URL
    text = re.sub(
        r"(!\[[^\]]*\]\()(?!(?:https?:|#|mailto:))([^)\s]+)(\))",
        lambda m: f"{m.group(1)}{raw}{m.group(2).lstrip('./')}{m.group(3)}",
        text,
    )
    # HTML <img src="..."> -> raw URL
    text = re.sub(
        r'(<img\b[^>]*\bsrc=")(?!(?:https?:|data:))([^"]+)(")',
        lambda m: f"{m.group(1)}{raw}{m.group(2).lstrip('./')}{m.group(3)}",
        text,
    )
    # Markdown 普通链接：[label](relative/path) -> blob URL（排除图片语法 ![]()）
    text = re.sub(
        r"(?<!!)(\[[^\]]+\]\()(?!(?:https?:|#|mailto:))([^)\s]+)(\))",
        lambda m: f"{m.group(1)}{blob}{m.group(2).lstrip('./')}{m.group(3)}",
        text,
    )
    return text


def dockerhub_login(username: str, password: str) -> str:
    req = urllib.request.Request(
        "https://hub.docker.com/v2/users/login/",
        data=json.dumps({"username": username, "password": password}).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    token = data.get("token")
    if not token:
        raise RuntimeError("Docker Hub 登录响应缺少 token")
    return token


def dockerhub_patch_readme(image: str, jwt_token: str, full_description: str) -> None:
    req = urllib.request.Request(
        f"https://hub.docker.com/v2/repositories/{image}/",
        data=json.dumps({"full_description": full_description}).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            "Authorization": f"JWT {jwt_token}",
        },
        method="PATCH",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        if resp.status != 200:
            raise RuntimeError(f"Docker Hub 更新失败：HTTP {resp.status}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--readme", default="README.md")
    ap.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "Akari-Ushio/banri"))
    ap.add_argument("--ref", default="main")
    ap.add_argument("--image", default=os.environ.get("IMAGE", "akariushio/banri"))
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    src = Path(args.readme).read_text(encoding="utf-8")
    out = rewrite_readme(src, repo=args.repo, ref=args.ref)
    size = len(out.encode("utf-8"))
    if size > MAX_BYTES:
        print(f"错误：转换后长度 {size} 字节，超过 Docker Hub 上限 {MAX_BYTES} 字节", file=sys.stderr)
        return 1

    if args.dry_run:
        sys.stdout.write(out)
        return 0

    username = os.environ.get("DOCKERHUB_USERNAME", "").strip()
    password = os.environ.get("DOCKERHUB_README_TOKEN", "").strip()
    if not username or not password:
        print("错误：缺少环境变量 DOCKERHUB_USERNAME 或 DOCKERHUB_README_TOKEN", file=sys.stderr)
        return 1

    try:
        jwt_token = dockerhub_login(username, password)
        dockerhub_patch_readme(args.image, jwt_token, out)
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")[:300]
        print(f"Docker Hub API 错误：HTTP {e.code} {body}", file=sys.stderr)
        return 1

    print(f"已同步 {args.readme} ({size} 字节) 到 Docker Hub {args.image}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
