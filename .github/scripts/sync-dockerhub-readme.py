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
OFFICIAL_REPO = "Akari-Ushio/banri"
OFFICIAL_REF = "refs/heads/main"


class SyncError(Exception):
    """仅携带经过白名单约束的操作名与错误类别，绝不包含响应正文或凭据。"""

    def __init__(self, operation: str, reason: str) -> None:
        super().__init__(f"{operation}: {reason}")
        self.operation = operation
        self.reason = reason


def mask_secret(value: str) -> None:
    if os.environ.get("GITHUB_ACTIONS") == "true" and value and "\n" not in value and "\r" not in value:
        print(f"::add-mask::{value}", flush=True)


def check_release_guard(
    *,
    repository: str,
    git_ref: str,
    event_sha: str,
    head_sha: str,
    expected_repo: str = OFFICIAL_REPO,
    expected_ref: str = OFFICIAL_REF,
) -> tuple[bool, str]:
    """校验仅允许正式仓库 main 的最新提交写入 Docker Hub Overview。"""
    if repository != expected_repo:
        return False, f"跳过：仓库不匹配（仅允许 {expected_repo}）"
    if git_ref != expected_ref:
        return False, f"跳过：分支不匹配（仅允许 {expected_ref}）"
    if not event_sha or not head_sha:
        return False, "跳过：缺少提交 SHA，无法确认是否为最新 main"
    if event_sha != head_sha:
        return False, "跳过：事件提交已落后于当前 main，拒绝旧任务覆盖正式简介"
    return True, "允许同步：正式仓库 main 最新提交"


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
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            raw_body = resp.read()
    except urllib.error.HTTPError as e:
        raise SyncError("login", f"HTTP {e.code}") from None
    except (urllib.error.URLError, TimeoutError, OSError):
        raise SyncError("login", "network_error") from None

    try:
        data = json.loads(raw_body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise SyncError("login", "invalid_json") from None

    token = data.get("token") if isinstance(data, dict) else None
    if not isinstance(token, str) or not token.strip():
        raise SyncError("login", "missing_token")
    if "\n" in token or "\r" in token:
        raise SyncError("login", "invalid_token")
    mask_secret(token)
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
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            status = resp.status
    except urllib.error.HTTPError as e:
        raise SyncError("patch_readme", f"HTTP {e.code}") from None
    except (urllib.error.URLError, TimeoutError, OSError):
        raise SyncError("patch_readme", "network_error") from None

    if status != 200:
        raise SyncError("patch_readme", f"HTTP {status}")


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--readme", default="README.md")
    ap.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", OFFICIAL_REPO))
    ap.add_argument("--ref", default="main")
    ap.add_argument("--image", default=os.environ.get("IMAGE", "akariushio/banri"))
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--check-guard", action="store_true")
    ap.add_argument("--git-ref", default=os.environ.get("GITHUB_REF", ""))
    ap.add_argument("--event-sha", default=os.environ.get("GITHUB_SHA", ""))
    ap.add_argument("--head-sha", default="")
    args = ap.parse_args(argv)

    if args.check_guard:
        allowed, message = check_release_guard(
            repository=args.repo,
            git_ref=args.git_ref,
            event_sha=args.event_sha,
            head_sha=args.head_sha,
        )
        print(message)
        return 0 if allowed else 2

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
    except SyncError as e:
        print(f"Docker Hub 同步失败：operation={e.operation} reason={e.reason}", file=sys.stderr)
        return 1

    print(f"已同步 {args.readme} ({size} 字节) 到 Docker Hub {args.image}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
