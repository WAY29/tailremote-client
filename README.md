# TailRemote Client

非官方 [TailRemote](https://tailremote.com/zh/docs) 桌面客户端。Tauri 2 + Rust，目标平台为 Windows 10/11 和 macOS 12+。主窗口管理设备和按键，连接后在单独的系统 WebView 中打开主机提供的官方网页。无需修改服务端，也不附带 Chromium。

Windows x64 便携版只需复制并运行 **一个 EXE**，无需同目录的 `WebView2Loader.dll`。加载器静态链接，浏览器内核仍使用系统的 [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/)。设备与偏好保存在本机用户目录，不随 EXE 迁移。

## 使用

客户端只运行一个主实例。再次打开时会唤起设备页，不会断开已有的远控会话。一个实例仍可打开多个远控窗口；Windows 的按键子进程不属于额外的客户端实例。

1. 在被控设备上启动 TailRemote。建议使用 v2.4.0 或更新版本，以支持 `_tailremote._tcp.local.` 广播。
2. 启动客户端，允许本地网络访问。设备页在前台每 30 秒静默发现设备，也可点击「发现的设备」右侧的「刷新」。
3. 右上角的 **发现 Tailscale 和 VPN 设备** 默认开启，手动关闭后会记住选择。请仅在有权访问的网络中使用。局域网广播和 Windows 的 WireGuard、ZeroTier 发现无需命令行工具。其他 VPN 的工具是可选来源，未安装会自动跳过。
4. 也可输入 `192.168.1.22`、`mac.local:7444`、`[fd12::1]:7444`、`mini.example.ts.net` 或官方完整链接。裸主机默认 HTTP 7444，`.ts.net` 默认 HTTPS 7443；完整 URL 保留原协议及端口。
5. 点击「发现的设备」中的「连接」，或在「快速连接」中输入地址、粘贴完整链接。默认在远程画面开始播放后才加入「我的设备」。仅发现、打开窗口、停留在口令页或连接失败都不会新增记录。若只想临时连接，先取消勾选「连接成功后加入我的设备」。

「我的设备」保留已保存的地址，包括暂时离线和旧版已保存的设备。同一地址不会同时出现在两组中。移除后，如果仍能自动发现，它会重新出现在「发现的设备」。设备列表只保存名称和地址（协议、主机、端口），不保存分享路径、参数或访问码。独立 WebView 可能保留服务器签发的登录 Cookie。

**首次直连**：在主机端选择对应的网络地址并点击「复制链接」。完整链接可直接用于「快速连接」。若已从设备列表打开会话，也可将链接粘贴进访问口令框，客户端会提取 `/t/…`、`/T/…` 或 `?token=…` 中的口令并提交官方表单。只有协议、主机和端口都一致时才会提交，不会在后台读取剪贴板。已登录的浏览器地址栏通常不再包含口令。

**信任边界**：广播和设备名称不能证明主机身份。直连 HTTP 仅适合可信局域网或加密 VPN；优先选择 Tailscale HTTPS。会话禁止跨来源页面跳转和新窗口。发现、打开会话和修改设置仅授权给本地 `main` 窗口。远程页只能通知自身会话已连接，不能指定要保存的地址。

### 自动发现

| 来源 | 条件 |
| --- | --- |
| 局域网 | 收到 TailRemote mDNS 广播，使用解析出的私网地址及服务端口，或公告的 Tailscale HTTPS 入口 |
| WireGuard（Windows） | 使用官方 WireGuard 隧道的动态邻居记录和明确指向单台主机的私网路由（IPv4 `/32`、IPv6 `/128`），验证直连端口 7444；不读取密钥或配置文件 |
| ZeroTier（Windows） | 直接读取 Windows 已启用的 ZeroTier 网卡及其已解析的私网邻居，验证直连端口 7444；不需要 ZeroTier CLI、管理员权限或 Central 令牌 |
| Tailscale / Headscale | `tailscale status --json` 中的在线桌面节点；非 `.ts.net` 节点尝试私网直连 |
| EasyTier | `easytier-cli -o json peer` 中的非本机虚拟地址 |
| NetBird | `netbird status --json` 中的已连接节点 |
| 其他 VPN | 使用可达的服务广播、手动链接或已保存的地址 |

**WireGuard 中心组网**：Windows 和 Mac 都连到同一中心服务器时，中心必须允许两端互访，Mac 上要开启 TailRemote 的 **直连网络（LAN / VPN）**。连接隧道后刷新设备列表。`AllowedIPs` 中的 `/24` 等网段不包含成员名单。如果双方尚未通信、Windows 缓存中没有 Mac，首次请在「快速连接」中输入 **Mac 的隧道 IP**（不是中心服务器的公网 Endpoint）并保存。若改过直连端口，请使用完整链接。

ZeroTier 的邻居缓存不是完整成员目录。若组播无法到达、双方尚未通信，或 ZeroTier 运行在路由器而非本机，请在主机端开启 **直连网络（LAN / VPN）**，复制主机的 ZeroTier 直连地址到「快速连接」并保存。非默认端口请使用完整链接。`zerotier-cli listpeers` 中的传输路径不是成员的虚拟地址。

客户端不遍历网段。它对候选入口发起有并发上限的 `GET /api/device` 请求，不附带登录凭据，不跟随重定向。`service: tailremote` 显示为在线；`401` 且 `authRequired: true` 的设备仍可连接，但不显示认证状态，因为发现请求与 WebView 登录态相互独立。列表中的毫秒数是接口响应时间，不是视频延迟。

### Windows VPN 直连与剪贴板

使用 WireGuard 或 ZeroTier 的私网 IP 直连时，客户端检查实际路由和 `/api/device`，仅对通过检查的 HTTP 来源（IP 和端口）在独立 WebView2 数据目录中启用安全上下文。不会更改 Chrome 或系统设置，也不会把 HTTP 变成 HTTPS。升级后对应地址可能需要重新登录一次。域名、普通局域网和公网 HTTP 页面不享受此例外。

远程画面在前台且连接有效时，官方 Viewer 可自动读取本机剪贴板进行同步，内容可能包含密码或验证码。请只连接可信设备。每次授权都会复查来源、前台焦点和 VPN 路由，不保存永久读取许可，不自动授予摄像头或麦克风权限。内核不支持时保留网页手动复制粘贴流程。

### 文件下载

远程 Mac 或 Windows 在 Finder、资源管理器中复制文件后，官方 Viewer 会显示下载操作。客户端会接管 TailRemote 自己的文件下载接口，并弹出系统「另存为」对话框。文件直接由客户端的原生下载任务保存，不会把 Direct Network 的认证 Cookie 交给网页或外部下载器。

- 下载界面显示文件名、进度、速度、失败状态和取消按钮。
- 网络超时、连接重置和临时 HTTP 错误会自动重试；认证失效会重新读取当前会话 Cookie 后再试一次。
- 客户端拒绝跨来源下载和重定向，不会把访问口令发送到其他主机。
- 客户端会探测远程宿主是否支持 HTTP Range。支持时，大文件可使用最多 4 个分段；不支持时自动使用单连接下载，不会重复下载完整文件。
- 取消或失败不会留下最终文件名。当前版本不保存跨客户端重启的断点任务。

### 键盘

- Windows 控制 Mac：默认 **Win → Option、Alt → Command、Ctrl → Control**。Mac 控制 Mac 默认保持原键位。设置中可交换任意两个修饰键、还原默认或关闭映射。
- 映射只在已连接的 macOS 远程画面中生效。官方网页的 Ctrl/Cmd 互换优先，请关闭它再使用本客户端映射。
- 不加载日常浏览器扩展。Windows 禁用 WebView2 浏览器快捷键；Mac 聚焦远程窗口时移除应用菜单快捷键。
- **Windows**：远控画面在前台时，所有能识别的物理键走同一条输入路径，窗口和全屏模式一致，不依赖 HTTPS。按默认映射，Mac 收到 `Ctrl+空格` → `Control+空格`、`Alt+空格` → `Command+空格`、`Alt+Tab` → `Command+Tab`。文字输入使用远端的键盘布局和输入法。
- **切回本机**：用鼠标点击任务栏或其他窗口。设备列表、口令框和设置面板使用本机输入。Windows 保留的安全组合（如 `Ctrl+Alt+Del`）无法保证转发；无对应物理键码的输入沿用网页处理，远端支持范围取决于 TailRemote 和被控系统。
- 每个 Windows 会话从同一 EXE 启动独立的按键进程，避免 WebView2 聚焦时同进程键盘回调失效。它只在所属远控画面有焦点时转发按键，不记录键入内容。关闭会话时进程退出。
- **释放键**：`Ctrl + Alt + Shift + K` 在本机处理，释放远端已按下的键和鼠标按钮。Windows 下松开组合键后可继续远控。非 Windows 客户端在工具栏进入全屏且支持 Keyboard Lock 时，释放键也会切换全屏接管状态。
- 切换窗口、退出全屏或更改映射时清理按键状态。若后续按键、点击或滚轮事件表明修饰键已经松开，客户端会补发缺失的释放事件。断网时无法保证释放事件能到达被控端。

## 开发

按 [Tauri 平台要求](https://v2.tauri.app/start/prerequisites/) 安装系统工具：Windows 需要 MSVC C++ Build Tools、Windows SDK 和 WebView2 Runtime，Mac 需要 Xcode 命令行工具。在目标系统的原生终端执行：

```sh
mise trust
mise install
mise exec -- npm ci
mise exec -- npm run dev
```

也可以直接使用 Node.js 24、Rust stable 和 npm。`web/` 是静态前端，无需额外的前端开发服务器。

```sh
mise exec -- npm test        # Node 键盘测试 + Rust 无 GUI 核心测试
mise exec -- npm run build   # 当前平台的应用和安装包
mise exec -- npm run build:portable   # Windows x64 单文件 EXE
```

安装包在 `src-tauri/target/release/bundle/`。便携版使用 MSVC 目标，产物在 `src-tauri/target/x86_64-pc-windows-msvc/release/tailremote-client.exe`，请勿用依赖外部 DLL 的 GNU 目标替代。

WSL2 中可按 [Tauri 交叉构建指南](https://v2.tauri.app/distribute/windows-installer/) 准备 LLVM、LLD、`cargo-xwin` 和 `x86_64-pc-windows-msvc` Rust 目标，执行 `mise exec -- npm run build:portable -- --runner cargo-xwin`。Linux 可运行核心测试，不是本版客户端的支持平台。

`src-tauri/src/viewer.js` 依赖官方 Viewer 的 `#stage`、`#screen`、`#connection` 和 `/api/status`。升级服务端后请验证访问码输入、终端 Ctrl+C、复制粘贴、切换焦点释放按键，以及 WebRTC 音视频。内核和硬件决定实际 H.264/HEVC 支持。
