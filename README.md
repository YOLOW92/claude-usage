# Claude 用量

看 Claude Code 每个模型用了多少 token、按 API 标价约合多少钱。一个很小的 Linux 原生窗口，只读本机记录，不联网。

![五种图互相变形](docs/morph.webp)

*A tiny native Linux window showing Claude Code token usage and list-price cost by model. Reads local session logs only, makes no network requests. The interface is in Chinese.*

（图中是合成数据。Images use synthetic data.）

## 有什么

- **五种图**：柱状、河流、日历、时钟、金额流向。换图时 2 万颗粒子从旧图飞成新图。
- **点进去看**：点柱子或日历格子，展开那一段的细节；右键或 `Esc` 返回，`1`–`5` 换图。
- **单价和估算**：每个型号的输入、输出、缓存写入、缓存读取分开列，附每百万 token 的标价。
- **长期可用**：历史自己存档，Claude Code 清掉旧记录后仍在；时间长了自动按周、月、季、年合并。

![窗口](docs/window.webp)

## 性能

16 核 Linux 电脑，约 1000×800 的窗口，在虚拟显示器里测：

| | |
|---|---|
| 启动到看见数字 | 约 120 ms |
| 变形动画每帧（2 万颗粒子，单线程，不用 GPU） | 约 0.7 ms |
| 没有新增时查一次（约 5,400 个文件、15 GB） | 约 3 ms |
| 第一次读完 15 GB | 约 6 s |
| 窗口静止时 | CPU 0，没有定时唤醒 |
| 独占内存 | 24–30 MB |

做法：不动的部分只画一次，每帧只重画真正变动的区域；粒子直接写像素，热循环用 AVX2，没有时走可移植的版本；日志只读新增的部分。没有第三方 Rust 依赖。

## 安装

需要 Linux、GTK 3 运行库（多数桌面自带，不需要 `-dev` 包）和 Rust。在 Ubuntu 26.04 上测试过。

```sh
git clone https://github.com/YOLOW92/claude-usage
cd claude-usage
./install.sh
```

装到 `~/.local`，不需要 sudo。之后在应用列表里搜"Claude 用量"，或用命令行：

```sh
claude-usage --text
```

## 口径

- 统计 `~/.claude/projects` 下的记录，桌面端 Code 和 CLI 都在内。不含 claude.ai 聊天、云端会话、Cowork 和别的电脑。
- 同一条消息只算一次，取最完整的用量、最早的时间；按本机时区分天。
- 金额是按 API 标价估算的，订阅账户不会按这个数扣钱。价格表在 [`src/price.rs`](src/price.rs)；表里没有的型号按同系列估，界面标 ≈。

## 存档

在 `~/.local/share/claude-usage`，只有统计数字、文件读取位置和去重编号，没有对话内容。90 天以前的逐小时数据并成每天一行。Claude Code 清掉旧记录之前至少要打开过一次，历史才接得上。

开发时设 `CLAUDE_USAGE_DATA=某个临时目录`，不碰自己的存档。`--png`、`--bench` 不开窗口就能出图和测每帧耗时，用法见 [`src/ui.rs`](src/ui.rs) 末尾。

## 许可证

[MIT](LICENSE)。个人项目，与 Anthropic 无关；Claude 是 Anthropic 的商标。
