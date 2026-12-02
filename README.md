# proxy-relay — 轻量单二进制 HTTP/CONNECT 中转代理（带 ZeroOmega 路由）

一个为局域网/内网设计的**单文件 Rust 代理**：把"本地应用 → 上游代理"的链路压到最少（一个二进制 + 一个 dotenv + 一个 ZeroOmega JSON），
同时把路由决策做到「按域名/IP 决定走哪条出口」——省掉浏览器插件里一堆规则，也免去了为每个客户端单独写代理配置。

> 功能上与旧的 `proxy_relay.py`（Python）完全等价，但内存占用从 ~17MB 降到 ~2MB。

## ✨ 特性

- **单文件、零依赖**：纯 `std`，`rustc -O` 直接编译，无需 cargo / crates.io；
- **ZeroOmega 路由**：直接读取 SwitchyOmega/ZeroOmega 导出的 `Options.json`，
  按文件顺序首条命中生效（含 `<local>`、CIDR、`*.x.com` 通配、`.google.com` 后缀等）；
- **三种动作**：
  - `PROXY` → 走 `.env` 的 `UPSTREAM_PROXY`（自动注入/替换上游 Basic 认证，内网 bypass 自动降级直连）
  - `direct` → 直连目标 IP/主机（适合国内规则、内网）
  - `BLACKHOLE` / 未知 profile → 立即断开
- **两类转发**：CONNECT 隧道（返回 `200 Connection established`）+ 绝对 URI HTTP 明文请求
  （自动改写为 Origin-form，不注入任何认证头）；
- **默认零依赖**：不需要任何第三方库；
- **小内存**：空载 RSS ~2MB，单连接一线程（256KB 栈），空闲 60s 断开；
- **可配监听**：`.env` 或 `--listen ip:port` 覆盖，不占用任何端口默认值
  （默认 `127.0.0.1:9077`）。

## 🚀 快速开始

**下载** Release 附件（6 平台：Windows/Linux/macOS × x64/arm64），把二进制放到任意位置。

```bash
# 源码编译（需要 rustc ≥1.65）
rustc -O -C strip=symbols proxy_relay.rs -o proxy-relay

# 配置
cp .env.example .env
# 编辑 .env：至少填 UPSTREAM_PROXY（其余可选）

# 运行
./proxy-relay
# 或覆盖监听地址/指定规则文件（CLI 优先级高于 .env）
./proxy-relay --listen 0.0.0.0:8080 --routing ./ZeroOmegaOptions.json
```

### .env 参考

| 变量 | 默认 | 说明 |
|---|---|---|
| `UPSTREAM_PROXY` | （必填） | `http://user:pass@host:port`，PROXY 规则命中时走此出口（user:pass 支持百分号编码的特殊字符） |
| `LISTEN_HOST` | `127.0.0.1` | 监听地址（`::`/`0.0.0.0`/具体 IP） |
| `LISTEN_PORT` | `9077` | 监听端口 |
| `ROUTING_FILE` | 无 | 路由规则文件路径。**省略=全走上游纯中转**（旧语义） |

### CLI

```
proxy-relay [-r|--routing FILE] [-l|--listen IP:PORT]
  -h|--help      帮助
```

## 🧭 路由规则

规则文件与 ZeroOmega 插件同构（`schemaVersion: 2`，`+SWITCH` profile），本仓库已附一份**真实可用的参考规则**
（515 条，包含 `<local>` / `*.github.com` / `*.deepseek.com` / `.google.*` 国家域名族 /
`*.cn` 等）：直接拷作模板，按自己的需求改。

语义说明：

- **顺序生效**：`+SWITCH.rules` 按文件顺序逐条判断，**首条命中即采用**；
- **默认**：无规则命中 → `+SWITCH.defaultProfileName`（本仓库参考规则的默认是 `direct`）；
- **条件类型**：
  - `HostWildcardCondition`：`*` 任意串、`?` 单字符（小写比较）；
    以 `.` 开头的模式视为后缀匹配（`.google.com` 同时命中裸域与子域）；
    纯 IP 与 `CIDR`（如 `10.0.0.0/8`）分别精确/按掩码匹配；`<local>` 命中回环+内网+私有段；
  - `BypassCondition`：与 `HostWildcardCondition` 等同，用于 bypassList；
  - `HostSuffixCondition`：后缀匹配；
- **动作映射**：`direct`→直连；`PROXY`→上游（认证注入）；
  `BLACKHOLE`/任何未知 profile→立即断开；`+PROXY` 的 `bypassList` 即使命中 PROXY 也**降级直连**；
- **不支持的条件类型**（Scheme/URL/正则等）静默跳过，不匹配。

修改规则文件后 `systemctl restart proxy-relay`（或重启进程）即生效。

## 🛠️ systemd 部署（参考）

一个典型的 systemd 单元（无需仓库内脚本归档，直接按下面模板写即可）：

```ini
[Unit]
Description=Proxy relay (ZeroOmega routes)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=suifei
WorkingDirectory=/home/suifei/proxy-relay
ExecStart=/home/suifei/proxy-relay/proxy-relay
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

## 📦 发布

CI 在 push tag `v*` 时编译 6 平台并上传 GitHub Release 资产：

| 平台 | target |
|---|---|
| Windows x64 | `x86_64-pc-windows-msvc` |
| Windows ARM64 | `aarch64-pc-windows-msvc` |
| Linux x64 | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |
| macOS x64 | `x86_64-apple-darwin` |
| macOS ARM64 | `aarch64-apple-darwin` |

本地构建：`rustc -O -C strip=symbols proxy_relay.rs -o proxy-relay`。

## 📁 仓库结构

```
proxy_relay.rs          # 单文件源码（全部功能）
ZeroOmegaOptions.json   # 真实可用的参考路由规则（含 515 条规则）
.env.example            # 环境变量模板（复制为 .env 使用）
```

## 📄 License

MIT（见 `LICENSE`）
