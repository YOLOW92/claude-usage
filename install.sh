#!/bin/sh
# 装到当前用户目录；旁边有现成的程序就用它，没有就编译，不需要 sudo。卸载：删掉下面三个文件；历史在 ~/.local/share/claude-usage
set -eu
cd "$(dirname "$0")"
if [ -f claude-usage ]; then
    BIN=claude-usage
else
    BIN=target/release/claude-usage
    [ "${1:-}" = "--no-build" ] || cargo build --release --offline
fi
D="$HOME/.local/share"
mkdir -p "$HOME/.local/bin" "$D/applications" "$D/icons/hicolor/scalable/apps"
install -m755 "$BIN" "$HOME/.local/bin/claude-usage"
install -m644 claude-usage.svg "$D/icons/hicolor/scalable/apps/claude-usage.svg"
# 文件名同时对上两种窗口标识：Wayland 用应用 ID，X11 用 StartupWMClass
rm -f "$D/applications/claude-usage.desktop"
cat > "$D/applications/local.ClaudeUsage.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Claude Usage
Name[zh_CN]=Claude 用量
Name[zh]=Claude 用量
Comment=Token usage by model for Claude Code and Codex
Comment[zh_CN]=Claude Code 和 Codex 每个模型的 token 用量
Exec=$HOME/.local/bin/claude-usage --float
StartupNotify=false
Actions=main;
Icon=claude-usage
Terminal=false
Categories=Utility;
Keywords=claude;codex;token;usage;用量;
StartupWMClass=claude-usage

[Desktop Action main]
Name=Open the main window
Name[zh_CN]=打开主窗口
Name[zh]=打开主窗口
Exec=$HOME/.local/bin/claude-usage
EOF
echo "Installed. Look for \"Claude Usage\" in your app list. 已安装，在应用列表里搜“Claude 用量”。"
