#!/usr/bin/env bash
# 用法：highest-tag.sh <仓库地址>
# 输出远端仓库里最高的正式版本标签（vX.Y.Z）。查询失败或一个正式版本都没有时以非 0 退出，不输出任何版本。
set -euo pipefail
repo=${1:?用法：highest-tag.sh <仓库地址>}
if ! refs=$(git ls-remote --tags --refs "$repo" 'v*'); then
  echo "::error::查询远端标签失败：$repo" >&2
  exit 2
fi
highest=$(printf '%s\n' "$refs" \
  | sed -n 's#.*refs/tags/\(v[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$#\1#p' \
  | sort -V | tail -n 1)
if [ -z "$highest" ]; then
  echo "::error::远端没有任何 vX.Y.Z 标签：$repo" >&2
  exit 3
fi
echo "$highest"
