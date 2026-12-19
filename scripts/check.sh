#!/usr/bin/env bash
#
# netdisk-lfs 单轮质量门禁：格式检查、clippy（所有 target）与全量测试。
#
# 用法：scripts/check.sh
# 环境变量：CARGO 覆盖 cargo 可执行文件（默认 PATH 里的 cargo）。
# 只做只读检查，不修改源码，也不访问外网（默认测试只连回环 fake 服务）。

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
CARGO="${CARGO:-cargo}"

cd -- "$REPO_ROOT"

info() { printf '\033[36m[check]\033[0m %s\n' "$*"; }

info "cargo fmt --check"
"$CARGO" fmt --check

info "cargo clippy --all-targets --all-features -- -D warnings"
"$CARGO" clippy --all-targets --all-features -- -D warnings

info "cargo test --all-targets"
"$CARGO" test --all-targets

info "全部通过"
