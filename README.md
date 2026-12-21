# uu_port_mapping

> **致谢 / Acknowledgments**
>
> 本项目基于开源项目 **[VallierDev/uu-remote-linux](https://github.com/VallierDev/uu-remote-linux)** 剥离和整理而来。  
> 衷心感谢原项目作者 **[@VallierDev](https://github.com/VallierDev)** 及所有贡献者对网易 UU 远程协议的研究与纯 Rust 实现，本项目正是在原项目的协议层、认证登录与端口转发代码基础上提取而成的独立轻量工具。
>
> 本项目为非官方个人工具，**与网易无关，也不是网易 UU 远程官方客户端**，沿用原项目的 **GPL-3.0** 开源协议（见 [LICENSE](LICENSE)）。

`uu_port_mapping` 是一个轻量级的**纯端口转发客户端与被控端**（跨平台支持 **Linux / Windows**），仅保留 UU 账号扫码登录、设备列表查询、客户端多端口转发（`run` / `portmap`）以及纯端口映射被控端模式（`serve`，允许远端连入本机或内网端口，不提供桌面控制）。

---

## 一、获取程序（下载预编译包或自行编译）

### 方式 1：直接下载 GitHub 预编译版本（推荐）

前往本仓库的 [Releases](https://github.com/bodphi/uu_port_mapping/releases)（或 [Actions](https://github.com/bodphi/uu_port_mapping/actions) 构建产物）下载对应平台的压缩包：

- **Linux (x86_64)**：`uu_port_mapping-*-x86_64-unknown-linux-gnu.tar.gz`
- **Linux (ARM64 / aarch64)**：`uu_port_mapping-*-aarch64-unknown-linux-gnu.tar.gz`
- **Windows (x86_64)**：`uu_port_mapping-*-x86_64-pc-windows-msvc.zip`（静态链接运行库，解压即用）

解压后即可直接运行 `uu_port_mapping`（Linux）或 `uu_port_mapping.exe`（Windows）。

### 方式 2：本地从源码编译

需要 Rust 工具链（`cargo` / `rustc`），无需 GTK、FFmpeg、SDL 或 X11 依赖：

```sh
git clone https://github.com/bodphi/uu_port_mapping.git
cd uu_port_mapping
cargo build --release --locked
```

编译产物位于：

- Linux：`./target/release/uu_port_mapping`
- Windows：`.\target\release\uu_port_mapping.exe`

（可选，Linux）安装到系统路径以便全局直接调用：

```sh
install -Dm755 target/release/uu_port_mapping ~/.local/bin/uu_port_mapping
```

### 方式 3：通过 GitHub Actions 自动编译打包

仓库内置了两套 GitHub Actions 工作流：

- **CI（[`.github/workflows/ci.yml`](.github/workflows/ci.yml)）**：每次推送到 `main`、提 PR 或在 GitHub 页面手动触发（`Run workflow`）时，自动在 Linux（`x86_64` / `aarch64`）与 Windows（`x86_64`）上运行测试、编译发布版并上传打包产物（Artifacts）。
- **Release（[`.github/workflows/release.yml`](.github/workflows/release.yml)）**：推送 `v*` 标签时自动编译、打包、生成 SHA256 校验文件并发布到 GitHub Releases：

```sh
git tag v0.1.0
git push origin v0.1.0
```

---

## 二、登录 UU 账号

> 如果本机已经通过 `uuremote-server login` 登录过，且 `~/.config/uuremote/config.json`（Windows 为 `%APPDATA%\uuremote\config.json`）仍有效，可跳过此步。

执行终端扫码登录：

```sh
# Linux
./uu_port_mapping login

# Windows (PowerShell / cmd)
.\uu_port_mapping.exe login
```

终端会打印二维码，使用 **网易 UU 远程手机 App** 扫码并在手机端确认即可。登录凭据会自动保存至配置文件（Linux 权限 `0600`）。

如需重新注册设备身份/名称，可附加 `--reset` 参数：

```sh
./uu_port_mapping login --reset
```

---

## 三、查看可用设备

运行以下命令列出当前账号下绑定或共享的设备：

```sh
# Linux
./uu_port_mapping devices

# Windows
.\uu_port_mapping.exe devices
```

输出示例（每行一个设备 JSON）：

```json
{"current":false,"device_id":"your-device-id-1","group":"my_binded_devices","name":"My-PC","online":true,"platform":1,"status":"CONNECTED"}
```

记下你要转发的目标设备的 `device_id`（需确认 `online: true` / `status: "CONNECTED"`）。

---

## 四、编写端口映射配置文件（CSV 格式）

### 1. 生成配置模板

```sh
# Linux（默认写入 ~/.config/uuremote/portmap.csv）
./uu_port_mapping init

# Windows（默认写入 %APPDATA%\uuremote\portmap.csv）
.\uu_port_mapping.exe init
```

也可用 `-c` 指定路径，如 `init -c ./portmap.csv`。

### 2. 编辑配置文件

每行一条规则，新增映射只需直接复制一行修改即可（支持 `#` 注释与可选表头）：

```csv
# alias,device_id,local_port,target_host,target_port[,enabled]
pc1-ssh,your-device-id-1,2221,127.0.0.1,22
pc1-web,your-device-id-1,8081,127.0.0.1,80
pc2-ssh,your-device-id-2,2222,127.0.0.1,22
# 暂时不用的规则可以在行首加 #，或者在末尾加 ,false
pc3-db,your-device-id-3,3306,192.168.1.50,3306,false
```

### 3. 列说明

| 列名 | 必填 | 说明 |
|---|---|---|
| `alias` | 是 | 规则别名（用于日志和终端区分端口，**启用的规则之间不可重复**） |
| `device_id` | 是 | 目标设备 ID（支持在同一个文件里混合配置多台设备） |
| `local_port` | 是 | 本机监听端口（绑定在 `127.0.0.1`，启用的规则之间不可重复） |
| `target_host` | 是 | 远端被控机可访问的目标地址（如 `127.0.0.1` 或远端内网 IP） |
| `target_port` | 是 | 远端目标端口（`1`–`65535`） |
| `enabled` | 否 | 第 6 列可选：`true`/`false`（或 `1`/`0`），省略时默认为 `true` |

> 程序同时兼容 `.json` 格式配置文件。

---

## 五、启动端口转发（客户端模式）

### 方式 1：使用默认配置文件

```sh
# Linux
./uu_port_mapping run

# Windows
.\uu_port_mapping.exe run
```

### 方式 2：指定自定义配置文件路径

```sh
./uu_port_mapping run -c ./portmap.csv
# 或通过环境变量：
UU_PORTMAP_CONFIG=./portmap.csv ./uu_port_mapping run
```

启动成功后，终端会按别名输出每条已监听的转发规则：

```text
[pc1-ssh] 127.0.0.1:2221 -> 127.0.0.1:22 (device=your-device-id-1)
[pc1-web] 127.0.0.1:8081 -> 127.0.0.1:80 (device=your-device-id-1)
```

此时即可在本机直接访问对应端口，例如：

```sh
ssh -p 2221 user@127.0.0.1
```

按 `Ctrl+C` 或发送 `SIGTERM` 即可平滑退出并关闭所有转发连接。

### 方式 3：单条命令快捷转发（不读配置文件）

```sh
./uu_port_mapping portmap <DEVICE_ID> <LOCAL_PORT> <TARGET_HOST> <TARGET_PORT>
```

---

## 六、被控端模式（让别人远程连入本机端口）

如果希望把**当前机器（Windows 或 Linux）的端口暴露给其他控制端连接**（支持官方 UU 远程端口映射功能或另一台机器上的 `uu_port_mapping run/portmap`），在完成 `login` 后运行：

```sh
# Linux
./uu_port_mapping serve

# Windows (PowerShell / cmd)
.\uu_port_mapping.exe serve
```

上线后会输出：

```text
Port-mapping host is online and ready (device_id=...). Press Ctrl+C to stop.
```

- 仅响应端口映射连接（自动忽略桌面画面远控请求，无需屏幕、FFmpeg 或图形权限）。
- 如果只允许远端访问本机回环地址（`127.0.0.1` / `localhost` / `::1`），禁止跳板访问同局域网其他机器，可加参数：
  ```sh
  ./uu_port_mapping serve --loopback-only
  ```

---

## 七、环境变量说明

| 环境变量 | 说明 |
|---|---|
| `UU_CONFIG` | 自定义登录凭据文件路径（Linux 默认 `~/.config/uuremote/config.json`，Windows 默认 `%APPDATA%\uuremote\config.json`） |
| `UU_PORTMAP_CONFIG` | 自定义端口映射配置文件路径（Linux 默认 `~/.config/uuremote/portmap.csv`，Windows 默认 `%APPDATA%\uuremote\portmap.csv`） |
| `UU_VIEWER_FORCE_RELAY=1` | 客户端模式：强制走云端 TURN 中继（当 P2P 直连受限或延迟较高时可尝试开启） |
| `UU_PORT_MAPPING=0` | 被控端模式：拒绝所有传入的端口映射请求 |
| `UU_PORT_MAPPING_LOOPBACK_ONLY=1` | 被控端模式：等效 `--loopback-only`，仅允许转发至本机回环地址 |
| `UU_USE_PROXY=1` | 允许 REST API、WebSocket 信令及 TURN over TCP/TLS 使用环境中的 HTTP/HTTPS 代理 |

---

## 八、后台长期运行（Linux systemd 用户服务示例）

如需在 Linux 后台常驻运行，可创建 `~/.config/systemd/user/uu-portmap.service`：

```ini
[Unit]
Description=UU Remote Port Mapping Client
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=%h/.local/bin/uu_port_mapping run
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
```

启用并启动服务：

```sh
systemctl --user daemon-reload
systemctl --user enable --now uu-portmap.service
journalctl --user -u uu-portmap.service -f
```

---

## 九、常见问题

1. **提示 `missing credential settings` 或 `Sign-in expired`**：执行 `uu_port_mapping login` 重新扫码登录。
2. **提示错误码 `2002`（被控端正在被远控中）**：远端设备当前已有其他控制端占用了会话，断开后再重连即可。
3. **提示 `Cannot bind local forwarding port`**：本机 `local_port` 已被其他程序占用，修改配置中的 `local_port` 后重试。
4. **提示 `Duplicate mapping alias`**：配置文件中有多条启用规则使用了相同的 `alias`，请为每条规则设置唯一别名。

---

## 十、致谢与开源协议

- 特别感谢原项目 **[VallierDev/uu-remote-linux](https://github.com/VallierDev/uu-remote-linux)** 及所有贡献者！本项目的 UU 远程信令、认证、WebRTC 数据通道及端口映射实现均源自该项目。
- 感谢 **[webrtc-rs](https://github.com/webrtc-rs/webrtc)** 社区提供的纯 Rust WebRTC 组件（`vendor/` 目录下包含 `uu-remote-linux` 对 `webrtc`、`webrtc-dtls`、`webrtc-ice`、`webrtc-srtp` 的补丁，保留其原有 MIT / Apache-2.0 协议）。
- 本项目遵循 **GNU General Public License v3.0 (GPL-3.0)** 开源协议，详见 [LICENSE](LICENSE)。
