<div align="center">

<img src="assets/icon.png" width="96" alt="icon">

# Cloudflare Tunnel 管理器

**一个用 Rust 编写的 Windows 桌面客户端，用来监控、守护和管理本机的 cloudflared 隧道。**

![platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078D6?logo=windows)
![rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust)
![gui](https://img.shields.io/badge/GUI-egui-4b7bec)
![license](https://img.shields.io/badge/license-MIT-green)

</div>

---

## 为什么做这个

用 `cloudflared service install` 装好的隧道服务，跑久了常常会出现**服务显示"运行中"，Cloudflare 面板却显示"离线"**的情况：进程还活着，但和 Cloudflare 边缘的连接已经全断了，Windows 服务管理器察觉不到。

这个客户端通过 cloudflared 自带的 metrics `/ready` 接口判断隧道是否**真正在线**，掉线后自动重启服务，并把隧道路由、版本升级、协议切换等常用操作集中到一个界面里。

## 功能

### 📡 监控与守护
- 实时检测 Windows 服务状态和隧道的**真实连接数**（自动探测 `127.0.0.1:20241-20245`）
- 连续 N 次检测离线后**自动重启服务**，可配置检测间隔、重启阈值和冷却时间
- 手动**启动 / 停止 / 重启**服务；手动停止后自动重启会暂停，不会把服务偷偷拉起来
- 检测到 Clash / mihomo 等代理把隧道域名解析成 fake-ip 时给出警告，并附上直连规则
- 事件日志记录每次掉线、恢复和重启

### ☁️ 云端状态
- 拉取账户下所有隧道的状态（正常 / 降级 / 离线）、连接数、所连数据中心、客户端版本、最近断开时间

### 🔀 路由管理
- 查看、新增、删除、排序隧道的**公共主机名路由**（ingress），保存到 Cloudflare
- 列出账户下的**所有域名**，添加路由时只需填子域名并从下拉框选择域名
- 可选**同步 DNS**：新增主机名时自动创建指向隧道的 CNAME，删除时一并移除
- 保留 `originRequest` 等其他配置字段不被覆盖

### ⬆️ 版本与安装
- 对比本机 cloudflared 与 [GitHub 最新发布](https://github.com/cloudflare/cloudflared/releases)，有新版本时提示
- **一键升级**：下载 → 校验 SHA256 → 试运行 → 替换 → 重启服务，失败自动回滚
- 本机没装 cloudflared 时提供**安装引导**：粘贴隧道令牌、从账户中选择隧道，或直接新建隧道，一键装成开机自启的服务

### ⚙️ 其他
- 连接协议切换：**自动 / http2 / quic**（只修改服务启动参数里的 `--protocol`，失败自动恢复）
- **系统托盘**：状态彩色图标、悬停提示、右键菜单（显示窗口 / 检测 / 启动 / 停止 / 重启 / 退出），关闭窗口时最小化到托盘
- API 令牌保存在 **Windows 凭据管理器**，不落盘为明文
- 单个 exe，静态链接运行库，无需安装任何运行时

## 下载与使用

1. 从 [Releases](https://github.com/SaulGoodCode/cf-tunnel-manager/releases) 下载 `cf-tunnel-manager.exe`，放到任意位置，双击运行。
2. 程序会请求**管理员权限**（UAC），用于自动重启、升级、安装和切换协议。
3. 本地监控**无需任何配置**，打开就能用。
4. 如需使用云端状态和路由管理，在「设置」中填入 Cloudflare API 令牌并选择账户。

### 运行要求

| 项目 | 要求 |
|---|---|
| 系统 | Windows 10 / 11（64 位） |
| 权限 | 管理员（启动时自动请求） |
| 显卡 | 支持 OpenGL / DirectX 的常规显卡驱动 |
| 网络 | 检查和升级 cloudflared 需能访问 GitHub；云端功能需能访问 Cloudflare API |

### API 令牌权限

Cloudflare 面板 → 我的个人资料 → API 令牌 → 创建令牌 → **创建自定义令牌**：

| 权限 | 用途 | 是否必需 |
|---|---|---|
| 账户 · Cloudflare Tunnel · 编辑 | 隧道状态、路由、获取 / 新建隧道 | ✅ 必需 |
| 账户 · 账户设置 · 读取 | 自动列出账户 | 可选（可手动填账户 ID） |
| 区域 · 区域 · 读取 | 列出域名 | 推荐 |
| 区域 · DNS · 编辑 | 自动创建 / 删除 CNAME | 推荐 |

## 工作原理

```
                     ┌──────────────── 本程序 ────────────────┐
 Windows 服务 (SCM) ◀─┤ 状态查询 / 启停 / 修改启动参数          │
 cloudflared metrics ◀┤ GET /ready → readyConnections          │
 Cloudflare API     ◀─┤ 隧道 / 配置 / 令牌 / 域名 / DNS         │
 GitHub Releases    ◀─┤ 最新版本 + SHA256                       │
                     └─────────────────────────────────────────┘
```

- **离线判定**：`/ready` 返回 200 表示在线；返回 503（进程在但无可用连接）或端口不可达都计为一次离线。
- **自动重启**：连续离线次数达到阈值、距上次重启超过冷却时间、未被手动停止时，才会重启。
- **配置存储**：普通设置在 `%APPDATA%\cf-tunnel-manager\config.json`，API 令牌在 Windows 凭据管理器。

## 常见问题

<details>
<summary><b>隧道服务在运行，但一直离线 / 隔一段时间就掉线？</b></summary>

如果本机开着 Clash / mihomo / Sparkle 等代理的 TUN 模式，cloudflared 的流量很可能被转发到代理节点，而大多数节点不放行隧道使用的 **7844 端口**。程序检测到 fake-ip（`198.18.0.0/15`）时会在监控页提示。

在代理的覆写规则中加入直连：

```yaml
rules:
  - PROCESS-NAME,cloudflared.exe,DIRECT
  - DOMAIN-SUFFIX,argotunnel.com,DIRECT
  - DOMAIN-SUFFIX,cftunnel.com,DIRECT
  - IP-CIDR,198.41.192.0/24,DIRECT,no-resolve
  - IP-CIDR,198.41.200.0/24,DIRECT,no-resolve
  - IP-CIDR6,2606:4700:a0::/48,DIRECT,no-resolve
  - IP-CIDR6,2606:4700:a8::/48,DIRECT,no-resolve
```
</details>

<details>
<summary><b>可以指定连接到哪个数据中心（比如香港）吗？</b></summary>

不能直接指定。cloudflared 连接的是 Anycast 地址，具体落到哪个机房由运营商的路由决定。在国内网络下，`http2`（TCP）常被路由到美西，`quic`（UDP）有时会被路由到香港，但 UDP 容易被运营商限速，可能导致连接数不足、显示「降级」。可以在监控页切换协议对比效果。
</details>

<details>
<summary><b>为什么每次打开都弹 UAC？</b></summary>

重启 / 停止服务、替换 cloudflared 程序、修改服务参数都需要管理员权限，所以 exe 内嵌了 `requireAdministrator` 清单。如果希望开机自动以管理员身份静默启动，可以用「任务计划程序」创建一个"使用最高权限运行"的登录触发任务。
</details>

<details>
<summary><b>升级失败会不会把隧道搞坏？</b></summary>

升级前会校验 SHA256 并试运行新版本；替换时把旧程序备份为 `cloudflared.exe.bak`，新版本服务启动失败会自动换回旧版本并重新启动。
</details>

## 从源码构建

需要 [Rust](https://rustup.rs/)（MSVC 工具链）和 Windows SDK（提供 `rc.exe`，用于嵌入图标和清单）。

```powershell
git clone https://github.com/SaulGoodCode/cf-tunnel-manager.git
cd cf-tunnel-manager
cargo build --release
# 产物：target\release\cf-tunnel-manager.exe
```

运行测试（测试程序同样带有管理员清单，可用 `RunAsInvoker` 跳过提权）：

```powershell
$env:__COMPAT_LAYER = 'RunAsInvoker'
cargo test --release
cargo test --release -- --ignored   # 额外执行真实下载并校验 SHA256 的测试
```

调试版可以用环境变量 `CFTM_TEST_SERVICE=<不存在的服务名>` 预览"未安装"时的界面（不会写入配置，release 版无此功能）。

### 项目结构

```
src/
├── main.rs        入口、中文字体加载
├── app.rs         egui 界面（监控 / 路由 / 设置、安装引导、升级对话框）
├── monitor.rs     后台监控线程、共享状态、自动重启、升级 / 安装 / 协议切换流程
├── local.rs       Windows 服务控制、metrics 探测、服务命令行与 --protocol 改写
├── cf_api.rs      Cloudflare API 客户端（隧道、配置、令牌、域名、DNS）
├── updater.rs     cloudflared 版本检测、下载、SHA256 校验、替换与回滚
├── installer.rs   全新安装 cloudflared 服务、令牌解析、fake-ip 检测
├── tray.rs        系统托盘图标与菜单
└── config.rs      配置文件与凭据管理器读写
build.rs           嵌入图标、管理员清单与文件信息
.cargo/config.toml 静态链接 C 运行时
```

### 主要依赖

[eframe / egui](https://github.com/emilk/egui) · [tray-icon](https://github.com/tauri-apps/tray-icon) · [windows-service](https://github.com/mullvad/windows-service-rs) · [ureq](https://github.com/algesten/ureq) · [keyring](https://github.com/open-source-cooperative/keyring-rs) · [winresource](https://github.com/BenjaminRi/winresource)

## 致谢

- 程序图标来自 [egui](https://github.com/emilk/egui) 项目（MIT / Apache-2.0）。
- 本项目与 Cloudflare, Inc. 无关联，"Cloudflare" 及相关名称为其各自所有者的商标。

## 许可证

本项目基于 [MIT 许可证](LICENSE) 开源。
