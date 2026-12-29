#!/usr/bin/env bash
# check-update-feed.sh — 机械校验桌面更新 feed 主备双通道可达且版本匹配。
# 用法：scripts/check-update-feed.sh 0.3.68
# 用法：scripts/check-update-feed.sh            # 不传版本则只校验可达与 JSON 合法
# 用法：scripts/check-update-feed.sh --github-only [0.3.68]
#   --github-only：只校验 GitHub latest 备选通道（供 cli-release.yml 在仅同步 GitHub release 时使用）。
# 通道契约（与 desktop/src-tauri/tauri.conf.json 对齐）：
#   1) 主源（MinIO S3 国内直连）：https://s3.ponyjob.top/pony-proxy/latest.json
#   2) 备选（GitHub Releases）：https://github.com/lanhui100/pproxy/releases/latest/download/latest.json
set -euo pipefail

GH_ONLY=0
declare -a POS
for a in "$@"; do
  [[ "$a" == "--github-only" ]] && GH_ONLY=1 || POS+=("$a")
done
EXPECTED="${POS[0]:-}"
REPO="lanhui100/pproxy"
MINIO_FEED="https://s3.ponyjob.top/pony-proxy/latest.json"
GH_FEED="https://github.com/${REPO}/releases/latest/download/latest.json"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

check_feed() {
  local label="$1" url="$2"
  local version="" url_plat=""
  for attempt in 1 2 3; do
    if curl -fsSL -m 30 -o "$TMP/feed.json" "$url" 2>/dev/null; then
      version="$(python3 -c "import json; d=json.load(open('$TMP/feed.json', encoding='utf-8')); print(d.get('version',''))" 2>/dev/null || true)"
      [[ -n "$version" ]] && break
    fi
    echo "WARN [$label] $url 第 $attempt 次不可用/非 feed，5s 后重试" >&2
    sleep 5
  done
  [[ -n "$version" ]] || fail "[$label] feed 不可达或非合法 JSON: $url"
  echo "OK  [$label] $url -> version=$version"
  if [[ -n "$EXPECTED" && "$version" != "$EXPECTED" ]]; then
    fail "[$label] 版本 $version != 期望 $EXPECTED"
  fi
  url_plat="$(python3 -c "import json; d=json.load(open('$TMP/feed.json', encoding='utf-8')); print(next(iter(d.get('platforms',{}).values()))['url'])" 2>/dev/null || true)"
  [[ -n "$url_plat" ]] || fail "[$label] feed 缺少 platforms.*.url: $url"
  curl -fsSI -m 30 -o /dev/null "$url_plat" || fail "[$label] 产物 URL 不可达: $url_plat"
  echo "OK  [$label] 产物URL -> $url_plat"
}

if (( GH_ONLY )); then
  echo "SKIP [MinIO] $MINIO_FEED（--github-only）"
  check_feed "GitHub" "$GH_FEED"
  echo "PASS: 更新 feed 校验完成（GitHub 通道 ✓）"
else
  check_feed "MinIO" "$MINIO_FEED"
  check_feed "GitHub" "$GH_FEED"
  echo "PASS: 更新 feed 双通道校验完成（MinIO 主源 ✓，GitHub 备选 ✓）"
fi
