#!/usr/bin/env bash
# 发版：同步版本号 → 构建 → 打 tag → 产出 GitHub Release 用的附件。
# 用法: scripts/release.sh v0.1.2.32
set -euo pipefail
V=${1:?要版本号，如 v0.1.2.32}
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

# git tag 写成 v0.1.2.32 没问题，但 Cargo 只收三段 semver，四段直接 build 失败。
# 映射：v0.1.2.32 -> 0.1.2+32（build metadata 合法，--version 仍然唯一可比）。
VER=${V#v}
case "$VER" in
  *.*.*.*) CARGO_VER="${VER%.*}+${VER##*.}" ;;
  *) CARGO_VER="$VER" ;;
esac
echo "==> Cargo.toml 版本同步为 $CARGO_VER（tag $V）"
sed -i "s/^version = .*/version = \"$CARGO_VER\"/" Cargo.toml
# 自检：非法版本号要在 build 之前就叫停，别把仓库留在编译不过的状态
if ! cargo metadata --no-deps --format-version 1 >/dev/null 2>&1; then
  echo "!! Cargo.toml 改完不合法（version=$CARGO_VER），已停手"
  exit 1
fi

echo "==> cargo build --release"
cargo build --release

echo "==> 附件打包"
ASSET=pi-dock-x86_64-linux.tar.gz
tar czf "/tmp/$ASSET" -C target/release pi-dock
ls -la "/tmp/$ASSET"

echo "==> commit + tag $V"
git add -A
git commit -m "release $V" -q || true
git tag -a "$V" -m "release $V"

BIN=$(command -v pi-dock || echo "$HOME/.local/bin/pi-dock")
echo "==> 本机安装到 $BIN"
install -m 755 target/release/pi-dock "$BIN"

cat <<DONE

接下来手动两步（push 和 Release 都需要你在场的凭据）：

  git push origin master "$V"
  gh release create "$V" "/tmp/$ASSET" --title "$V" --generate-notes

之后任何机器上： pi-dock update   （从 Releases 下载产物，不需要 Rust）
DONE
