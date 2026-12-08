# 可选扩展

默认构建使用 `agent-standard`，提供 Agent、Web 和管理 CLI。以下扩展通过 Cargo features 按需构建。

| 扩展 | 功能 | 构建选项 |
| --- | --- | --- |
| [P2P 文件与 GPUI 桌面](p2p-file) | 原生桌面、共享 GPUI 控件，以及文件收发工作台、Web 面板和 CLI 命令 | `desktop-client` 标准桌面、`desktop-files` 文件增强桌面、`agent-full` 文件增强 Agent |
| [独立 CLI](standalone-cli) | `p2p_file` 独立隧道、测速与信令。文件命令复用 P2P 文件扩展 | `standalone`、`standalone-files` |

```sh
cargo build --locked --no-default-features --features desktop-client --bin p2p-desktop
cargo build --locked --no-default-features --features desktop-files --bin p2p-desktop
cargo build --locked --no-default-features --features agent-full --bin p2p-agent --bin p2p-node
cargo build --locked --no-default-features --features standalone --bin p2p_file
```
