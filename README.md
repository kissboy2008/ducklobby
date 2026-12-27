# PS游戏联机大厅（DuckLobby）v0.9.4

一个面向 PS1 联机对战的 Windows 桌面大厅原型：Rust/egui 客户端 + Go 后端。玩家自备 DuckStation 与游戏镜像，大厅负责账号、房间、聊天、联机启动单和房主直传发现。

> 本仓库是 **v0.9.4 纯源码快照**。不包含 EasyTier、DuckStation、游戏 ROM、已编译发布包或任何服务器部署凭据。

## 功能

- **账号与房间**：注册/登录、英文 ID、公共聊天、房间聊天、2/4 人房、观战、中途加入、准备状态。两种聊天的每条消息都在发送者 ID 前显示 `[HH:MM:SS]` 本地时间；同一账号跨大厅/房间共用 **1 秒 1 句** 冷却，超速返回 `429 CHAT_TOO_FAST`。
- **联机启动单**：Go 后端按房主/玩家/观战角色下发 DuckStation `-netplay` 参数、输入延迟、玩家名、房间密码与虚拟局域网地址。
- **自备 ROM**：启动时扫描 `<duckstation_dir>/roms` 的单文件 `.chd / .iso / .img / .pbp`，顶部“选择游戏”为下拉菜单；任意文件名的 stem 作为游戏序列号，无服务器固定游戏目录。
- **房主直传缺失 ROM**：同房房主在 EasyTier 虚拟 IP 上启动临时只读 TCP 文件服务；客人缺 ROM 时从房主直传，`.part` 断点续传，SHA-256 校验通过后落盘。大厅只发布 `host_address/transfer_port/rom_file` 元数据，不存储或代理 ROM 字节。
- **无在线 ROM 下载**：服务器清单只保留客户端自身更新，不含游戏下载。
- **首次游戏设置**：登录/注册页右侧“游戏设置”，首次必须选择实际存在的 `duckstation.exe`（任意目录）；`roms` 由其父目录确定。
- **配置文件跟随 exe**：`config.json` 保存在 `启动大厅.exe` 同层。包内 DuckStation 保存相对路径，外部 DuckStation 保存绝对路径；仅移动 exe 而没带配置会强制重新设置并登入。
- **默认窗口大小与自由缩放**：Windows 下启动时以物理外框约 1700×1300 像素居中打开；启动后窗口可自由拖拽、最大化和调整到最小逻辑尺寸 1000×680，布局随窗口尺寸自适应。
- **Neon Arcade UI**：深靛蓝 + 电光紫 + 玫红行动色 + 青色状态点；两块等宽等高主卡、底部公共聊天、圆角控件；输入延迟控件悬停显示 0/1/2/3–4 帧实测含义与适用网络；中继模式界面统一显示“服务器中转”。
- **程序图标**：使用 CityPNG PlayStation 3D Logo（用户指定素材）生成透明背景多尺寸 Windows ICO，同时写入 exe 资源并设置运行时窗口图标。

## 目录

```text
client/        Rust 客户端（eframe/egui 0.31.1，glow）
  src/main.rs        窗口、登录/设置、大厅、房间、更新、UDP/VPN 协调
  src/api.rs         Go API 模型与统一调用
  src/roms.rs        roms 扫描与安全文件名
  src/romtransfer.rs 房主只读 TCP 分享 / 客人续传与 SHA-256
  src/downloads.rs   启动器更新下载（Range、进度、校验）
  src/vpn.rs         EasyTier 进程与虚拟 IP 自动探测
  assets/            NotoSansSC 字体、app-icon.ico / app-icon-256.rgba / app-icon.rc
server/        Go 后端（标准库 + gorilla/websocket + SQLite）
  lobby.go           房间/成员/启动单/ROM元数据/直传端点
  hub.go             WebSocket 在线状态
  store.go           SQLite 用户与会话
  main.go            路由、鉴权、限流、静态下载
  downloads.go       客户端更新清单与 Range
design/        UI 设计系统说明
```

## 构建

### Rust 客户端

需要 Rust stable（GNU x86_64 工具链）与 MinGW-w64；`client/build.rs` 负责 Windows GUI 子系统。

```powershell
cd client
cargo test
cargo build --release
# 产物 client\target\release\ducklobby.exe
```

首次运行会按需请求管理员权限以启动虚拟网卡。运行时需要外部提供 EasyTier/Wintun 与 DuckStation；它们不属于本仓库。

### Go 后端

```powershell
cd server
$env:CGO_ENABLED='0'
go test -count=1 .
$env:GOOS='linux'; $env:GOARCH='amd64'
go build -trimpath -ldflags '-s -w' -o lianji-server .
```

后端默认本地 HTTP 监听与数据目录由 `main.go` 环境变量控制；生产应在反向代理后提供 HTTPS/WSS。

## 玩家流程

1. 将启动大厅、EasyTier 运行组件和 DuckStation 放在任意可写目录；游戏镜像放入 `duckstation\roms`。
2. 启动后首次自动打开“游戏设置”，选择实际 `duckstation.exe`，确认后登入/注册。配置写入 exe 同层 `config.json`。
3. 大厅下拉选择已扫描游戏，设置人数/延迟/直连或中继后创建房间。
4. 玩家加入并准备；房主开始后各自点击“启动游戏”，参数由后端启动单下发。
5. 玩家缺少房主所选 ROM：进入同房后等待双方虚拟局域网就绪，点击“向房主请求直传 ROM”。同 LAN 或 NAT 可打洞时走真实 P2P；若回退 EasyTier relay，数据仍可能经中继节点转发。
6. 关闭 DuckStation 后客户端自动离开/解散房间并回大厅。

## 格式与边界

- 扫描与房主直传只支持单文件 `.chd / .iso / .img / .pbp`；多轨 `.cue/.bin/.m3u` 请自行转为 `.chd`。
- `config.json` 含登录令牌，不应提交或分发。
- 直传协议使用二进制握手 `DLROM001` + 文件名 + 大小 + SHA-256；已有 `.part` 偏移续传，校验失败删除损坏文件。
- 本快照未包含任何游戏 ROM、BIOS、模拟器二进制或第三方联机运行库；使用需自行准备并遵守所在地法律与软件许可。

## 测试

- Rust：11 项单元测试（含 RFC3339 时间戳解析/本地时间格式化、路径规范化、ROM 扫描、真实本地 TCP 直传续传/SHA-256、启动器更新工具、VPN 解析/配置等）。
- Go：13 项测试（含精确 999ms/1s 冷却边界、鉴权、房间生命周期、角色启动单、中继容量、WebSocket、任意自备 ROM 房与直传端点、下载 Range 等）。

## 版本

- `v0.9.4`：恢复窗口自由拖拽/最大化（默认启动仍是约1700×1300物理像素，最小逻辑尺寸1000×680）。
- `v0.9.3`：大厅与房间聊天在发送者 ID 前显示本地时间 `[HH:MM:SS]`；聊天限速从 250ms 提升到 **1 秒 1 句**，大厅/房间共享冷却。
- `v0.9.2`：增加输入延迟悬停说明、将“中转 Relay”改为“服务器中转”、增加应用与窗口图标。
- `v0.9.1`：登录/游戏设置精简提示；配置跟随 exe；自备 ROM 下拉；房主直传；Neon Arcade UI。
- 完整更新历史与验证记录仅在发布归档中，不随本源码仓库存放。
