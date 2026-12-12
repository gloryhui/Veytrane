# 服务导航与管理台

导航 HTML 和 HTTP 管理 API 由 `p2p-agent` 同一 Rust 进程托管，macOS、Windows、Linux 统一监听本机回环 `http://127.0.0.1:3001/`。Python 只负责一次性准备配置、生成静态导航页或执行单次同步，不是常驻后端。

## 当前边界

- `p2p-agent` 负责导航 HTTP 服务、管理 API、配置 revision、预览保存和 P2P 核心重建。
- `scripts/install-navigation-control.py` 是兼容准备工具：保存集成配置并生成/保留私有页，不启动 Agent。
- `scripts/update-service-navigation.py` 是一次性同步器：读取节点配置后更新 HTML 数据块，随后退出。
- 旧独立 Python HTTP 导航后端、Nginx 路由和独立系统启动项不再属于新安装方案。旧 gateway 退役和本机真实迁移由部署主流程处理，准备工具不会停止、删除或改写其他服务。
- 安装工具不写 Agent 身份、不修改 Agent 主配置、不注册系统服务，也不重启 Agent。

2026-11-14 已在当前 Mac 完成内置导航迁移：`p2p-agent` 同一进程直接监听 IPv4/IPv6 回环 3001，旧 Python 导航启动项已停用，导航专用 Nginx 配置已移出加载范围，其他 Nginx 站点继续运行。迁移前后本机节点配置与身份文件逐字节一致；两端配置版本、设置内容和节点身份一致，Mac 26 条、Ubuntu 1 条转发均监听且 peer 就绪。已实读两端服务目录，并通过既有 Ubuntu 管理映射取得 HTTP 200。

Windows、Linux 共用这套 Rust 实现，目前提供隔离逻辑验证，尚未在这两个系统完成内置导航实机部署。迁移前的二进制、启动配置和私有文件保留在本机私有备份中；仓库不包含这些身份、凭据或完整私有配置。

## 配置位置

Agent 的 `installed.json` 提供实际 `data_dir`。升级后的 Rust Agent 默认读取：

```text
<data_dir 的父目录>/navigation/config.json
```

标准资产布局：

```text
<data_dir 父目录>/navigation/
  config.json
  service-navigation.html
  control/
```

也可以显式启动 Agent：

```sh
p2p-agent --data-dir <data_dir> --navigation-config <配置文件绝对路径>
```

`--no-navigation` 可关闭可选导航，即使默认配置已存在也只启动 P2P 节点。显式指定一个尚不存在的导航配置文件时，Rust 使用该路径所在目录的默认值生成私有页面，无需 Python HTTP 后端。

本文和示例使用标准默认布局。准备工具只允许 `config.json`、私有页和状态目录位于 `<data_dir 父目录>/navigation/` 内，拒绝跳出该目录的路径、符号链接和不可归属文件。

三个平台默认：

```json
{
  "http": {
    "port": 3001,
    "public_port": 3001
  }
}
```

旧 Mac 配置中的 `17790 / 3001` 在后端和公开端口同时出现时会归一为 `3001 / 3001`。新 Rust 解析器使用同一迁移规则。

## 配置格式

不要填写顶层 `platform`；运行时操作系统决定 `macos`、`windows` 或 `linux`。`navigation_root` 和 `config_file` 也是运行时字段。

```json
{
  "schema_version": 1,
  "local_name": "设备显示名",
  "installed": "/绝对路径/installed.json",
  "page": "/绝对路径/navigation/service-navigation.html",
  "state_dir": "/绝对路径/navigation/control",
  "http": {
    "port": 3001,
    "public_port": 3001
  },
  "remote": null,
  "peers": {
    "22222222222222222222222222222222": {
      "name": "Office Windows",
      "platform": "windows",
      "targets": {
        "windows-rdp": "192.0.2.10:3389"
      }
    }
  },
  "lifecycle": {
    "kind": "none",
    "service": null,
    "definition": null
  },
  "agent_web": "http://127.0.0.1:7789/"
}
```

- `installed`：本机 Agent 安装元数据。`data_dir` 决定默认导航目录。
- `page`：集成 Agent 返回的私有 HTML 路径，必须在标准导航目录内。
- `state_dir`：预览、展示设置和操作状态等私有状态目录。
- `remote`：可选可信 SSH 管理通道。为 `null` 时使用本机 Agent 的只读授权服务目录。
- `peers[完整NodeId].targets`：只属于该设备的用户确认目标，按服务 ID 配置。配置目标标记 `targetSource=user-confirmed`，但保持 `targetVerified=false`，直到通过可信管理通道实读远端配置。
- `agent_web`：另一个显式运行的 `p2p-node web` 网关，不是导航服务。三平台默认填写 `http://127.0.0.1:7789/`；需要另行运行网关，实际地址以配置为准。

示例配置：

- [`macos.json`](../examples/navigation/macos.json)
- [`windows.json`](../examples/navigation/windows.json)
- [`linux.json`](../examples/navigation/linux.json)

## 准备内置导航

macOS：

```sh
python3 scripts/install-navigation-control.py \
  --config /绝对路径/navigation.json
```

Windows PowerShell：

```powershell
py -3 .\scripts\install-navigation-control.py `
  --config C:\绝对路径\navigation.json
```

Linux：

```sh
python3 scripts/install-navigation-control.py \
  --config /绝对路径/navigation.json
```

准备工具会：

1. 读取 `installed.json`，确认当前用户的 Agent 数据目录。
2. 校验导航端口为 `3001`，配置、页面和状态路径都在 `data_dir 父目录/navigation/`。
3. 将不含运行时字段的配置私有写入标准 `config.json`。
4. 以单次子进程运行 `update-service-navigation.py` 生成私有页。
5. 同步失败但已有可用私有页时保留旧页；首次失败时生成仅包含本机节点入口的私有页。

成功输出示例：

```json
{
  "integrated": true,
  "prepared": true,
  "requires_agent_restart": true,
  "agent_started": false,
  "agent_restarted": false,
  "config": "/.../navigation/config.json",
  "page": "/.../navigation/service-navigation.html",
  "page_source": "remote-or-authorized-catalog",
  "port": 3001
}
```

`requires_agent_restart=true` 表示需要由 Agent 宿主升级/启动流程加载内置导航。准备工具只设置该状态，不执行重启。

兼容参数：

- `--replace`：保留旧调用兼容；当前不启动、不重启 Agent，也不删除旧 gateway。
- `--no-autostart`：保留旧调用兼容；当前安装器本来就不会注册或启动任何宿主。
- `--foreground`：与 `--no-autostart` 等价，只表示兼容；不创建 runtime，不运行 Python HTTP 服务。
- `--installed`、`--page`、`--state-dir`：准备工具的一次性路径覆盖；最终仍受标准导航目录归属校验。
- `--ssh-host`：覆盖非空 `remote.ssh_host`。

该 Python 工具只用于过渡。原生安装/配置 CLI 就绪后可替换脚本，输出契约仍使用 `integrated`、`requires_agent_restart`、`config` 和 `page`。

## 单次同步

映射或展示信息变化后运行：

```sh
python3 scripts/update-service-navigation.py \
  --navigation-config /绝对路径/navigation/config.json \
  --output /绝对路径/navigation/service-navigation.html
```

现有 Mac 兼容入口仍可使用：

```sh
python3 scripts/update-service-navigation.py --ssh-host ubuntu
```

同步器选项：

- `--navigation-config PATH`：跨平台配置；省略时使用平台默认配置。
- `--output PATH`：HTML 输出路径；省略时使用 `config.page`。
- `--template PATH`：无凭据 HTML 模板，默认使用仓库 `service-navigation.html`。
- `--config PATH`：旧调用兼容，覆盖本机 `node.json`。
- `--node-cli PATH`：覆盖本机 `p2p-node`。
- `--ssh-host HOST`：兼容旧调用，覆盖独立 SSH 别名。

`--output` 与 `config.page` 相同时，同步器先完成可选凭据读取，再以私有权限一次性原子替换。凭据读取失败时旧私有页保持不变。

启用 Mac 私有登录标记后，Chromium、RustFS 登录信息和当前 DSH token 只写入私有页。POSIX 权限为 `0600`，Windows 使用当前用户 ACL；仓库模板不带真实凭据。

微信远程桌面使用 `show-wechat-selkies-login`。macOS、Windows、Linux 配置可信 `remote` 时均可启用。旧交接分支中的 `show-wechat-login` 不属于主线支持，需改用 `show-wechat-selkies-login`。仅对已启用、协议为 HTTPS、授权服务目录包含 `wechat-selkies` 且远端节点与目标均核验的映射读取凭据。读取时核对容器由主线 `~/app/docker-deployments/wechat-selkies/compose.yaml` 管理，并核对容器发布的 HostIp/HostPort 与当前目标一致。密码默认显示为圆点，复制按钮仍复制原值。失败时保留原私有页和文件 ACL。该标记不影响其他登录凭据。

## 管理操作

三个平台从 `http://127.0.0.1:3001/` 使用管理功能。HTML 和 API 都由 Agent 的 Rust 宿主直接提供，HTTP 只监听本机回环。

- **配置/预览**：选择已配对设备和已发布服务，填写本机回环监听。预览保留 10 分钟，并在保存前重新检查两端 revision、服务授权和端口。
- **保存**：只应用预览中明确选择的本地规则和受管理远端服务变化。远端先提交、本机后提交；本机确定失败时尝试恢复远端，结果未知时必须刷新核对。
- **单条重启**：只停止并重新启动所选转发，保留启用、自动启动、其他规则和 Agent 进程。
- **设备重连**：断开并重新认证指定 peer；该设备的全部转发可能短暂中断，完成请求不等于认证已成功，需刷新确认。
- **整 Agent 重启**：由 Rust 宿主在原进程中重建 P2P 核心，HTTP 导航保持可用；全部本机 P2P 转发和活动流会短暂中断。不会重启远端 Agent、容器或业务服务，也不需要外部 Python 辅助进程。
- **状态语义**：启用、自动启动和监听只表示配置或运行状态，不证明应用协议、登录或业务功能健康。

监控默认关闭，只在页面可见且有焦点时前台轮询；不启用后台同步或整页刷新。

## 启动与日志

导航不再拥有独立启动项。Agent 的既有系统启动方式继续负责：

- macOS：launchd LaunchAgent。
- Linux：systemd 用户服务；是否使用 linger 由现有 Agent 运维决定。
- Windows：当前用户计划任务。

准备工具不安装、替换或控制这些启动项。导航日志随 Agent 宿主输出，不再有 `p2p-file-navigation-control` Python 服务日志、`navigation-server.py` runtime 或独立 stdout/stderr 文件。

配置、私有页和状态位于标准导航目录。每次同步都通过临时文件原子替换；准备失败时不会以不带原凭据的页面覆盖已有私有页。

## 网络排障

使用配套版本的 Agent 和导航页，打开本机 `http://127.0.0.1:3001/`，进入「活动与诊断 → 诊断日志」。已有私有页可按「单次同步」更新。每个进程只记录自己的连接，Live 和 Sub2API 的记录在各自的数据目录中。

1. 先看「历史」。选择设备和故障时间，勾选「仅异常」定位失败行。记下连接编号，取消「仅异常」后按完整编号查询，查看失败前后的事件。页面时间为 UTC+8。监听、信令或网络初始化可能尚未分配连接编号，排查这类故障时清空编号并选择全部设备。
2. 「导出 JSON」只导出当前筛选结果。历史保留阶段、结果、耗时、系统错误码和数值指标，用摘要替代设备、映射和连接标识。编号用于关联同一本机的记录。两端对照时用时间、方向和阶段匹配。
3. 需要复现时，在操作前点「开始采集」，复现后点「停止」。默认 90 秒，可选 5、15 或 60 分钟。关闭页面只停止前台查询。采集结束后页面显示 `diagnostics/capture-*.jsonl` 文件名、结束原因、写入条数及非零丢弃条数。当前进程保留最近一次结束报告，接口的 `bytes` 字段可用于核对文件大小。
4. **实时日志和详细采集可能含 IP、端口与完整设备 ID。** 对外排障优先分享历史导出，详细文件留在本机并先检查敏感字段。遇到写入失败或丢弃提示时，检查目录权限、可用空间和采集范围，缺失的记录无法补录。

| 看到的记录 | 下一步检查 |
|---|---|
| `udp_bind`、`stun_dns`、`stun_probe`、`candidates` | 两个地址族并行准备，每族默认共用 3 秒 STUN 时限，DNS 最多用一半。后续测试超时仍可保留首次公网映射。没有公网映射时检查本地候选，无信令地址直连可跳过 STUN。 |
| `signal_dns`、`signal_tcp`、`signal_tls`、`register`、`heartbeat` | 心跳出站成功表示已写入，入站成功表示收到 Pong。默认每 60 秒发送，注册后或上次 Pong 后 150 秒未收到确认会重连信令、重发仍挂起的查询，已认证的 P2P 通道继续使用。 |
| `lookup`、`punch`、`dial`、`accept`、`relay` | 按连接编号看各次拨号的 `family`、`route`、`elapsedMs` 和结果。`cancelled` 可能是另一条路径已胜出。以 `transport` 的 `direct` 或 `relay` 和详细文件的 `session_winner.path_kind` 核实实际选路。中继时地址族指本机到中继的一段。 |
| `identity`、`hello_*`、`ready_*`、`authorization` | 核对身份、协商收发和授权结果。详细文件的 `session_quic_negotiation` 提供流偏移、FIN 和关闭信息。 |
| `listener`、`forward_wait` | Agent 冷启动时端口占用只影响对应映射，重试间隔从 0.5 秒逐步增加到 30 秒。若已监听但在等待连接，继续查设备配对和授权。保存新配置时仍会先验证新监听能否建立。 |
| `forward_open`、`forward_bridge` | `unknown_service` 先查服务是否已发布且对当前设备可见，`service_busy` 查并发额度，`target_unavailable` 查远端目标监听，`service_timeout` 查目标响应耗时。 |
| `http_probe` | Sub2API 专用客户端在状态变化时记录状态码和耗时。2xx、301、302、303、307、308 允许首次打开浏览器。401、403 核对应用授权，404、5xx 核对上游服务。收到这些 HTTP 错误时设备通道仍可用。 |
| `port_rotation`、`republish`、`recovery` | 对照旧连接关闭和新连接建立的先后顺序。详细模式约每 5 秒记录活动连接的 `session_quic_quality`，可查看 RTT、MTU、丢包与拥塞窗口。 |

Agent、Live 两端和 Sub2API 两端默认在各自的 `diagnostics/history-*.json` 保存脱敏历史。每段最多 256 条，达到条数或跨 UTC 日时轮换，最多 8 段，共 2048 条。详细采集独立保存，每份最多 1 MiB、4096 条或 3600 秒，先到即停。管理台已有 8 份 `capture-*.jsonl` 时拒绝新建，需先将旧文件移至安全位置。

出现「历史不完整」时，`skippedSegments` 表示跳过的损坏或不兼容分段数。读取与轮换保留这些原文件，其余分段仍可用。所有分段都损坏时会停止写入历史。先保留排障文件，再检查磁盘、文件权限和程序版本。降级前先导出所需记录，旧版本可能无法读取新增字段。

`p2p-agent`、`live-gateway`、`live-viewer`、`p2p-sub2api-gateway` 启动时可加 `--diagnostic-log <新文件的绝对路径> --diagnostic-seconds 90`。父目录须已存在，路径中不能含符号链接或重解析点。固定版 `sub2api-client` 通过 `VEYTRANE_DIAGNOSTIC_LOG` 和 `VEYTRANE_DIAGNOSTIC_SECONDS` 环境变量采集，仍然无命令行参数。为排查启动阶段的问题，应在启动前配置采集。

Live 两端默认 `--ip-family dual-stack`，可指定 `ipv4-only` 或 `ipv6-only` 排查单栈问题。双栈信令配对有可用 IPv6 候选时，发起端先尝试 IPv6，IPv4 延后 200 毫秒参与竞速。只有 IPv4 候选时直接尝试 IPv4。

观看端和 Sub2API 专用客户端收到信令确认目标尚未上线后，会保留本次配对请求，目标上线后继续连接。普通手动查询保留 15 秒超时。客户端与信令服务均更新后，查询被拒绝会立即通知对应设备及其等待中的映射。旧服务端返回的通用拒绝只记入信令诊断，未能关联的普通查询仍按超时处理。

## 验证

Rust 导航回归与原有 Agent 进程回归：

```sh
cargo test --locked -p veytrane-web-management
cargo test --test node_agent_process \
  agent_process_config_transaction_idempotency_restart_and_ownership
cargo test --locked --features node --test node_agent_process \
  direct_diagnostics_link_authorized_quic_to_a_failed_tcp_open
cargo build --release --bin p2p-agent --bin p2p-node
python3 scripts/navigation-native-smoke.py --bin-dir target/release
```

原生 smoke 使用独立临时身份、节点目录和随机回环端口启动真实 Rust Agent，验证同进程页面/API、单条转发幂等、私有采集和脱敏历史、预览保存，以及核心重建时 HTTP 保持可用、身份和保存配置不变。它不使用已安装 Agent、不连接真实 peer 或 SSH。Python 在这里仅作为测试驱动，运行中的网页服务始终是 Rust。

离线回归：

```sh
python3 scripts/navigation-install-tests.py
python3 scripts/navigation-platform-tests.py
python3 scripts/navigation-sync-tests.py
python3 -m py_compile scripts/install-navigation-control.py \
  scripts/navigation_platform.py \
  scripts/update-service-navigation.py
git diff --check
```

测试使用临时安装元数据、临时节点配置和模拟同步结果，不启动 Python HTTP、Nginx 或 Agent，不访问真实节点。覆盖默认端口、旧 Mac 端口归一、标准路径归属、私有写入、私有页失败保留、兼容参数和未实例化独立宿主。
