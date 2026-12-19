#!/usr/bin/env bash
#
# netdisk-lfs 单轮质量门禁：格式检查、clippy（所有 target）、全量测试与 doctest。
#
# 用法：scripts/check.sh
# 环境变量：CARGO 覆盖 cargo 可执行文件（默认 PATH 里的 cargo）。
# 只做只读检查，不修改源码，也不访问外网（默认测试只连回环 fake 服务）。
# clippy/test 带 --locked：门禁只读受版本管理的 Cargo.lock，不修改依赖解析。

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
CARGO="${CARGO:-cargo}"

cd -- "$REPO_ROOT"

# info: 以青色 [check] 前缀把消息打印到 stdout。
# 参数：$* 为要打印的消息正文；无返回值，仅产生 stdout 输出。
info() { printf '\033[36m[check]\033[0m %s\n' "$*"; }

info "cargo fmt --check"
"$CARGO" fmt --check

info "cargo clippy --locked --all-targets --all-features -- -D warnings"
"$CARGO" clippy --locked --all-targets --all-features -- -D warnings

info "cargo test --locked --all-targets"
"$CARGO" test --locked --all-targets

# --all-targets 不覆盖 doctest；单独跑一遍 lib 文档示例。
info "cargo test --locked --doc"
"$CARGO" test --locked --doc

info "全部通过"
