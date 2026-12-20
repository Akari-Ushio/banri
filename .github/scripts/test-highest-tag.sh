#!/usr/bin/env bash
# highest-tag.sh 的回归检查：查询失败必须非 0 且不输出版本；最高版本按语义版本排序。
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1：期望 [$2] 实得 [$3]"; fail=1; fi; }

git init -q --bare "$work/repo.git"
git init -q "$work/src"
git -C "$work/src" -c user.name=t -c user.email=t@t.invalid commit -q --allow-empty -m init
for t in v1.9.0 v1.11.1 v1.11.10 v1.11.2 v2.0.0-rc1 vfoo; do git -C "$work/src" tag "$t"; done
git -C "$work/src" push -q "$work/repo.git" --tags

out=$("$here/highest-tag.sh" "$work/repo.git"); rc=$?
check "最高版本按语义版本排序且忽略预发布/非版本标签" "0 v1.11.10" "$rc $out"

out=$("$here/highest-tag.sh" "$work/不存在.git" 2>/dev/null); rc=$?
check "查询失败非 0 且不输出版本" "nonzero " "$([ $rc -ne 0 ] && echo nonzero) $out"

git init -q --bare "$work/empty.git"
out=$("$here/highest-tag.sh" "$work/empty.git" 2>/dev/null); rc=$?
check "没有正式版本时非 0" "nonzero " "$([ $rc -ne 0 ] && echo nonzero) $out"

# 旧版晚于新版完成：v1.11.1 的 latest 作业在 v1.12.0 推出标签后才拿到锁，重查结果不能让它移动 latest
git -C "$work/src" tag v1.12.0 && git -C "$work/src" push -q "$work/repo.git" v1.12.0
out=$("$here/highest-tag.sh" "$work/repo.git"); [ "$out" = v1.11.1 ] && d=move || d=skip
check "旧版晚完成时重查后不移动 latest" "skip" "$d"

exit $fail
