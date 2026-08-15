#!/bin/bash
# Build script for peri on AArch64 (aarch64-unknown-linux-musl)
# Target: aarch64-unknown-linux-musl (64-bit ARM, musl libc, fully static)
#
# Environment:
#   CC_aarch64_unknown_linux_musl - musl C 编译器（链接 C 依赖，如 sqlx bundled /
#                                   aws-lc-sys）。脚本自动探测下列候选，可显式覆盖：
#                                   aarch64-linux-musl-gcc / aarch64-unknown-linux-musl-gcc
#
# Usage:
#   ./scripts/build_static_aarch64.sh      # release build (default)
#   ./scripts/build_static_aarch64.sh dev  # dev build
#   ./scripts/build_static_aarch64.sh pkg  # build release and create deploy tarball

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$SCRIPT_DIR"

# AArch64 musl target
TARGET="aarch64-unknown-linux-musl"

# 使用 stable 工具链避免 nightly 问题（动态解析，不硬编码宿主架构）；
# 解析失败时回退到 PATH 中的 cargo/rustc。
RUSTUP_BIN_DIR="$(rustup which --toolchain stable rustc 2>/dev/null | xargs -r dirname || true)"
export RUSTC="${RUSTUP_BIN_DIR:+$RUSTUP_BIN_DIR/rustc}"
export CARGO="${RUSTUP_BIN_DIR:+$RUSTUP_BIN_DIR/cargo}"
[ -x "$RUSTC" ] && [ -x "$CARGO" ] || {
    export RUSTC="$(command -v rustc)"
    export CARGO="$(command -v cargo)"
}

# 确保 AArch64 musl target 已安装
"$CARGO" +stable target add "$TARGET" 2>/dev/null || true

# musl C 编译器：默认取本机候选，可经 CC_aarch64_unknown_linux_musl 覆盖
# （cargo 默认找 aarch64-unknown-linux-musl-gcc，但多数发行版安装的是
#   aarch64-linux-musl-gcc，名字不匹配会导致链接失败，故显式设置）。
if [ -z "${CC_aarch64_unknown_linux_musl:-}" ]; then
    for cc in aarch64-linux-musl-gcc aarch64-unknown-linux-musl-gcc; do
        if command -v "$cc" >/dev/null 2>&1; then
            export CC_aarch64_unknown_linux_musl="$cc"
            break
        fi
    done
fi
if [ -z "${CC_aarch64_unknown_linux_musl:-}" ]; then
    echo "WARNING: 未找到 aarch64 musl C 编译器（如 aarch64-linux-musl-gcc）。" >&2
    echo "         链接阶段若失败，请安装 musl 交叉工具链或设置" >&2
    echo "         CC_aarch64_unknown_linux_musl 环境变量。" >&2
fi

MODE="${1:-release}"

build_release() {
    echo "=== Building peri for AArch64 (musl static, release) ==="
    # Static linking: musl target 默认开启 crt-static → 完全静态可执行文件
    "$CARGO" build --target "$TARGET" --release
    echo ""
    echo "=== Output ==="
    ls -lh "$SCRIPT_DIR/target/$TARGET/release/peri"
    echo ""
    echo "=== File info ==="
    file "$SCRIPT_DIR/target/$TARGET/release/peri"
    echo ""
    echo "=== Checking dependencies ==="
    ldd "$SCRIPT_DIR/target/$TARGET/release/peri" 2>/dev/null || echo "(static binary - ldd shows no dynamic dependencies)"
}

build_dev() {
    echo "=== Building peri for AArch64 (musl static, dev) ==="
    "$CARGO" build --target "$TARGET"
    echo ""
    echo "=== Output ==="
    ls -lh "$SCRIPT_DIR/target/$TARGET/debug/peri"
    echo ""
    echo "=== File info ==="
    file "$SCRIPT_DIR/target/$TARGET/debug/peri"
}

package_deploy() {
    echo ""
    echo "=== Creating deploy package ==="

    PERI_BIN="$SCRIPT_DIR/target/$TARGET/release/peri"
    if [ ! -f "$PERI_BIN" ]; then
        echo "Release binary not found, run: $0 release"
        exit 1
    fi

    PKG_DIR="$SCRIPT_DIR/deploy/peri-aarch64-v0.2.0"
    mkdir -p "$PKG_DIR"

    # Copy binary only (static linking - no .so libraries needed)
    cp "$PERI_BIN" "$PKG_DIR/peri"

    # Create tarball
    DATE=$(date +%Y%m%d)
    PKG_TAR="$SCRIPT_DIR/deploy/peri-aarch64-v0.2.0-$DATE.tar.gz"
    cd "$SCRIPT_DIR/deploy"
    tar -czf "$PKG_TAR" \
        --exclude='deploy.sh' \
        --exclude='*.sh' \
        --exclude='README.md' \
        --exclude='env.example' \
        --exclude='lib/' \
        'peri-aarch64-v0.2.0'
    cd "$SCRIPT_DIR"

    echo ""
    echo "=== Deploy package created ==="
    ls -lh "$PKG_TAR"
    echo ""
    echo "Package contents:"
    tar -tzf "$PKG_TAR" | head -10
    echo ""
    echo "To deploy:"
    echo "  tar -xzf $PKG_TAR -C /"
    echo "  # Then on target:"
    echo "  /opt/peri/peri --print 'hello'"
}

case "$MODE" in
    release)
        build_release
        echo ""
        echo "=== Build complete ==="
        echo "Target: $TARGET"
        echo ""
        echo "To deploy: scp target/$TARGET/release/peri root@<board-ip>:/usr/local/bin/"
        ;;
    dev)
        build_dev
        echo ""
        echo "=== Build complete ==="
        echo "Target: $TARGET"
        ;;
    pkg)
        build_release
        package_deploy
        ;;
    *)
        echo "Unknown mode: $MODE"
        echo "Usage: $0 [release|dev|pkg]"
        exit 1
        ;;
esac
