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


def dockerhub_login(username: str, password: str, opener=urllib.request.urlopen) -> str:
    req = urllib.request.Request(
        "https://hub.docker.com/v2/users/login/",
        data=json.dumps({"username": username, "password": password}).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "application/json"},
        method="POST",
    )
    with opener(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    token = data.get("token")
    if not isinstance(token, str) or not token:
        raise ValueError("missing token")
    return token


def dockerhub_patch_readme(
    image: str, jwt_token: str, full_description: str, opener=urllib.request.urlopen
) -> None:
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
    with opener(req, timeout=30) as resp:
        if resp.status != 200:
            raise urllib.error.HTTPError(req.full_url, resp.status, "unexpected status", None, None)


def sync(
    *,
    image: str,
    username: str,
    password: str,
    full_description: str,
    opener=urllib.request.urlopen,
    err=sys.stderr,
) -> int:
    action = "login"
    try:
        jwt_token = dockerhub_login(username, password, opener=opener)
        action = "patch_readme"
        dockerhub_patch_readme(image, jwt_token, full_description, opener=opener)
    except urllib.error.HTTPError as e:
        # 只输出固定操作名与 HTTP 状态码，严禁输出服务端响应正文或凭据
        print(f"Docker Hub {action} 失败：HTTP {e.code}", file=err)
        return 1
    except urllib.error.URLError:
        print(f"Docker Hub {action} 失败：网络错误或超时", file=err)
        return 1
    except TimeoutError:
        print(f"Docker Hub {action} 失败：请求超时", file=err)
        return 1
    except (json.JSONDecodeError, ValueError):
        print(f"Docker Hub {action} 失败：响应格式无效", file=err)
        return 1
    return 0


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

    code = sync(
        image=args.image,
        username=username,
        password=password,
        full_description=out,
    )
    if code != 0:
        return code

    print(f"已同步 {args.readme} ({size} 字节) 到 Docker Hub {args.image}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
