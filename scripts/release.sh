#!/bin/bash
# ============================================================================
# release.sh — Peri 版本发布脚本
#
# 用法:
#   ./scripts/release.sh agent-v2.9.0          # 发布 agent（修改 workspace 版本）
#   ./scripts/release.sh agent-v2.9.0 --dry     # 预览，不实际执行
#
# 流程:
#   1. 校验 tag 格式
#   2. 更新 workspace Cargo.toml version
#   3. 提交 "chore: bump version to <ver>"
#   4. 创建 annotated tag
#   5. 打印后续操作
#
# 依赖: bash >= 4, git, sed
# ============================================================================

set -euo pipefail
export LC_ALL=C

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

info()    { echo -e "${GREEN}[INFO]${NC}  $*"; }
warn()    { echo -e "${YELLOW}[WARN]${NC}  $*"; }
error()   { echo -e "${RED}[ERROR]${NC} $*" >&2; }
step()    { echo -e "${CYAN}[STEP]${NC}  $*"; }

# --- 定位项目根目录（脚本所在仓库的根）---
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

# --- 参数解析 ---
TAG="${1:-}"
DRY_RUN=false

if [[ -z "$TAG" ]]; then
    echo "用法: $0 <tag> [--dry]"
    echo ""
    echo "示例:"
    echo "  $0 agent-v2.9.0"
    echo "  $0 agent-v2.9.0 --dry"
    echo ""
    echo "支持的 tag 前缀:"
    echo "  agent-v*    → 更新 workspace Cargo.toml version"
    echo "  agm-v*      → 更新 agm/Cargo.toml version"
    exit 1
fi

if [[ "${2:-}" == "--dry" ]]; then
    DRY_RUN=true
    warn "Dry-run 模式，不会执行实际修改"
fi

# --- 校验 tag 格式 ---
# agent-v<semver> 或 agm-v<semver>
if [[ "$TAG" =~ ^(agent|agm)-v(.+)$ ]]; then
    PREFIX="${BASH_REMATCH[1]}"
    VERSION="${BASH_REMATCH[2]}"
else
    error "tag 格式错误: $TAG"
    echo "  期望格式: agent-v<semver>  或   agm-v<semver>"
    echo "  例如: agent-v2.9.0"
    exit 1
fi

# 校验 semver 格式（宽松：数字.数字.数字，允许 pre-release 后缀）
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.]+)?$ ]]; then
    error "版本号格式不合法: $VERSION（期望 semver，如 2.9.0 或 2.9.0-beta.1）"
    exit 1
fi

# --- 检查工作区是否干净 ---
if ! git diff --quiet HEAD; then
    error "工作区有未提交的修改，请先 commit 或 stash"
    git status --short
    exit 1
fi

# --- 检查 tag 是否已存在 ---
if git tag -l "$TAG" | grep -q .; then
    error "tag '$TAG' 已存在"
    exit 1
fi

# ============================================================================
# 确定要修改的文件
# ============================================================================
case "$PREFIX" in
    agent)
        TARGET_FILE="Cargo.toml"          # root workspace 版本
        SCOPE_MSG="workspace" ;;
    agm)
        TARGET_FILE="agm/Cargo.toml"      # agm 有自己的 CI
        SCOPE_MSG="agm" ;;
esac

# --- 确认当前版本 ---
CURRENT_VERSION="$(grep '^version = ' "$TARGET_FILE" | head -1 | sed 's/^version = "\(.*\)"/\1/')"

echo ""
info "tag:         ${CYAN}${TAG}${NC}"
info "scope:       ${SCOPE_MSG}"
if [[ "$TARGET_FILE" == "Cargo.toml" ]]; then
    info "workspace:   ${CYAN}${CURRENT_VERSION}${NC} → ${CYAN}${VERSION}${NC}"
else
    info "file:        ${TARGET_FILE}"
    info "version:     ${CYAN}${CURRENT_VERSION}${NC} → ${CYAN}${VERSION}${NC}"
fi

# --- 检查是否已是相同版本 ---
if [[ "$CURRENT_VERSION" == "$VERSION" ]]; then
    warn "当前版本已经是 $VERSION，无需更新"
    exit 0
fi

echo ""

# ============================================================================
# 步骤 1/4：更新版本号
# ============================================================================
step "1/4: 更新 ${TARGET_FILE} version ${CURRENT_VERSION} → ${VERSION}"

if $DRY_RUN; then
    info "  [dry-run] sed -i \"s/^version = \\\"${CURRENT_VERSION}\\\"/version = \\\"${VERSION}\\\"/\" ${TARGET_FILE}"
else
    sed -i "s/^version = \"${CURRENT_VERSION}\"/version = \"${VERSION}\"/" "$TARGET_FILE"
    info "  done."
fi

# ============================================================================
# 步骤 2/4：更新 Cargo.lock（如需），简单验证
# ============================================================================
step "2/4: 验证版本号更新"

if $DRY_RUN; then
    info "  [dry-run] 跳过验证"
else
    # 检查是否改成功了
    UPDATED="$(grep '^version = ' "$TARGET_FILE" | head -1 | sed 's/^version = "\(.*\)"/\1/')"
    if [[ "$UPDATED" != "$VERSION" ]]; then
        error "版本号更新失败，期望 ${VERSION}，实际 ${UPDATED}"
        exit 1
    fi
    info "  版本号已更新为 ${CYAN}${VERSION}${NC}"

    # 刷新 Cargo.lock：workspace 版本变更后，lock 中成员 crate 的 version 字段
    # 仍钉在旧值（如 0.2.0），不刷新会导致发布 commit/tag 携带 stale lock，
    # checkout 后首次 build 即弄脏工作区。`cargo update -w` 只重解析 workspace
    # 成员，不动依赖版本（比全量 check 快，且不编译）。
    info "  运行 cargo update -w 刷新 Cargo.lock..."
    cargo update -w > /dev/null 2>&1 || {
        error "Cargo.lock 刷新失败（cargo update -w）"
        exit 1
    }
    info "  ✅ Cargo.lock 已刷新"

    # 跑 cargo check 轻量验证（只查 workspace 根 crate，避免全量构建）
    # 注意：有些 crate 可能 workspace = true 继承版本，检查不会报错
    info "  运行 cargo verify-project 确认 Cargo.toml 合法..."
    cargo verify-project > /dev/null 2>&1 || {
        error "Cargo.toml 验证失败"
        exit 1
    }
    info "  ✅ Cargo.toml 合法"
fi

# ============================================================================
# 步骤 3/4：提交 + 打 tag
# ============================================================================
step "3/4: 提交并创建 tag"

COMMIT_MSG="chore: bump ${SCOPE_MSG} version to ${VERSION}"

if $DRY_RUN; then
    info "  [dry-run] git add ${TARGET_FILE}"
    if [[ "$PREFIX" == "agent" ]]; then
        info "  [dry-run] git add Cargo.lock"
    fi
    info "  [dry-run] git commit -m \"${COMMIT_MSG}\""
    info "  [dry-run] git tag -a ${TAG} -m \"${TAG}\""
else
    git add "$TARGET_FILE"
    # workspace 版本 bump 会刷新 Cargo.lock（agent 前缀），随版本提交一起发布
    if [[ "$PREFIX" == "agent" ]]; then
        git add Cargo.lock
    fi
    git commit -m "$COMMIT_MSG"
    git tag -a "$TAG" -m "$TAG"
    info "  已创建 commit + tag: ${CYAN}${TAG}${NC}"
fi

# ============================================================================
# 步骤 4/4：打印后续操作
# ============================================================================
step "4/4: 完成"

echo ""
echo "──────────────────────────────────────────────"
echo "  发布版本: ${CYAN}${TAG}${NC}"
echo "  版本号:   ${CYAN}${VERSION}${NC}"
echo "  修改文件: ${TARGET_FILE}"
echo "──────────────────────────────────────────────"
echo ""

info "✅ release.sh 执行完成"
echo ""
echo -e "${YELLOW}▶ 下一步操作${NC}"
echo ""
echo "  推送到 origin 触发 CI 发布："
echo ""
echo "    git push origin main"
echo "    git push origin ${TAG}"
echo ""
echo "  CI 会自动构建并发布 GitHub Release。"
echo "  （.github/workflows/release-agent.yml 由 agent-v* tag 触发）"
echo ""

# --- 提醒更新 CHANGELOG ---
echo -e "${YELLOW}▶ 别忘了更新 CHANGELOG.md${NC}"
echo ""
echo "  在 CHANGELOG.md 顶部追加新版本条目："
echo ""
echo "    ## v${VERSION} — $(date +%F)"
echo ""
echo "    ### Features"
echo "    - ..."
echo ""
echo "    ### Bug Fixes"
echo "    - ..."
echo ""
