#!/bin/sh
# 编译并装到当前用户目录，不需要 sudo。卸载：删掉下面三个文件；历史在 ~/.local/share/claude-usage
set -eu
cd "$(dirname "$0")"
[ "${1:-}" = "--no-build" ] || cargo build --release --offline
D="$HOME/.local/share"
mkdir -p "$HOME/.local/bin" "$D/applications" "$D/icons/hicolor/scalable/apps"
install -m755 target/release/claude-usage "$HOME/.local/bin/claude-usage"
install -m644 claude-usage.svg "$D/icons/hicolor/scalable/apps/claude-usage.svg"
# 文件名同时对上两种窗口标识：Wayland 用应用 ID，X11 用 StartupWMClass
rm -f "$D/applications/claude-usage.desktop"
cat > "$D/applications/local.ClaudeUsage.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Claude 用量
Name[en]=Claude Usage
Comment=本机 Claude Code 每个模型的 token 用量
Exec=$HOME/.local/bin/claude-usage
Icon=claude-usage
Terminal=false
Categories=Utility;
Keywords=claude;token;usage;用量;
StartupWMClass=claude-usage
EOF
echo "已安装。在应用列表里搜“Claude 用量”。"
