#!/usr/bin/env bash
#
# 本地 CI：格式化检查 → clippy → 测试 三连。
# 全部通过才算过，任一失败立即中止。
#
# 用法：
#   ./scripts/ci.sh              # 完整检查
#   ./scripts/ci.sh --fix        # 先自动格式化，再检查
#   ./scripts/ci.sh --verbose    # 显示完整输出（默认只显示末尾若干行）
#
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

FIX=0
VERBOSE=0
for arg in "$@"; do
    case "$arg" in
        --fix)     FIX=1 ;;
        --verbose) VERBOSE=1 ;;
        -h|--help)
            sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            printf '未知参数: %s\n' "$arg" >&2
            exit 2
            ;;
    esac
done

# 颜色输出；非终端环境自动关闭，避免日志里混入转义字符
if [[ -t 1 ]]; then
    RED=$'\e[31m'; GREEN=$'\e[32m'; BOLD=$'\e[1m'; RESET=$'\e[0m'
else
    RED=''; GREEN=''; BOLD=''; RESET=''
fi

STEP_NO=0

# 检查日志落在这里，避免依赖 /tmp
LOG_DIR="target/ci-logs"
mkdir -p "$LOG_DIR" || exit 1

step() {
    STEP_NO=$((STEP_NO + 1))
    printf '\n%s[%d/3] %s%s\n' "$BOLD" "$STEP_NO" "$1" "$RESET"
}

# 执行命令并保留真实退出码。
# 不用管道，避免 `cmd | tail` 让 $? 变成 tail 的状态。
# 输出先落临时文件：成功时默认只打印末尾，失败时打印全部。
run_check() {
    local label="$1"; shift
    local log
    # 不用 mktemp：部分受限环境下 /tmp 路径会被安全策略拒绝，
    # 改为项目内固定目录，构建产物目录本就被 gitignore 忽略。
    local log="$LOG_DIR/${label//[^a-zA-Z0-9]/_}.log"

    "$@" >"$log" 2>&1
    local status=$?

    if [[ $status -eq 0 ]]; then
        if [[ $VERBOSE -eq 1 ]]; then
            cat "$log"
        fi
        printf '%s  ✓ %s%s\n' "$GREEN" "$label" "$RESET"
    else
        printf '%s  ✗ %s%s\n' "$RED" "$label" "$RESET"
        if [[ $VERBOSE -eq 1 ]]; then
            cat "$log"
        else
            tail -40 "$log"
        fi
    fi

    rm -f "$log"
    return $status
}

# ---------------------------------------------------------------- 1. 格式化
step "cargo fmt"

if [[ $FIX -eq 1 ]]; then
    if run_check "已自动格式化" cargo fmt --all; then
        :
    else
        printf '\n%sCI 中止：格式化未通过%s\n' "$RED" "$RESET"
        exit 1
    fi
else
    # --check 只检查不改动，返回非零说明有文件未格式化
    if ! run_check "格式一致（失败则运行 ./scripts/ci.sh --fix 自动修复）" \
        cargo fmt --all -- --check; then
        printf '\n%sCI 中止：格式化未通过%s\n' "$RED" "$RESET"
        exit 1
    fi
fi

# ------------------------------------------------------------------ 2. clippy
step "cargo clippy --all-targets -- -D warnings"
CLIPPY_OK=1
run_check "clippy 零告警" \
    cargo clippy --all-targets -- -D warnings || CLIPPY_OK=0

# ------------------------------------------------------------------- 3. 测试
step "cargo test"
TEST_OK=1
run_check "测试全部通过" cargo test --all-targets || TEST_OK=0

# -------------------------------------------------------------------- 汇总
printf '\n'
if [[ $CLIPPY_OK -eq 1 && $TEST_OK -eq 1 ]]; then
    printf '%s全部检查通过%s\n' "$GREEN$BOLD" "$RESET"
    exit 0
fi

printf '%sCI 未通过，请修复上方标红项%s\n' "$RED$BOLD" "$RESET"
exit 1
