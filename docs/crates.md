# 可复用 crates

正式版 `main` 采用双层授权：`crates/` 下 11 个独立可复用的公共基础 crate 继续采用 MIT，应用层（`apps/`、`crates/` 下的内部产品 crate 及 `tools/media-bench`）采用 `AGPL-3.0-only` 并提供单独商业授权。产品构建不读取 `research/`。基础库按状态归属形成单向依赖：Windows 控制复用平台无关的输入状态机；Windows 文本复用文本事务模型和控制库的强窗口身份；捕获和视频共同依赖图形设备与图像模型。当前没有执行 crates.io 发布。

| crate | 对应用层提供的能力 | 留给应用层的职责 |
| --- | --- | --- |
| `anyremote-windows-graphics` | 共享 D3D11 设备与上下文锁、自有 BGRA/R8/NV12 图像、上传/裁剪/读回、BT.709 转换与 alpha 处理 | 适配器选择策略、显示窗口/交换链、帧调度、设备更换后的应用恢复 |
| `anyremote-windows-video` | H.264 编解码、GPU/显式软件路径、帧时间与序列、流换代、关键帧恢复、取消/期限、独立 alpha | 网络序列化/可靠性、码率自适应、帧调度、窗口身份绑定、显示与音画同步 |
| `anyremote-windows-capture` | HWND / HMONITOR 的事件驱动 WGC、自有 GPU 帧、显式 CPU 读回、帧率配置及源关闭状态 | 窗口家族、DPI、会话、编码、显示、权限、UAC 路由及系统调用的进程隔离 |
| `anyremote-input` | 原始键盘消息解析、发送/接收批次与 epoch、部分注入计数、键盘/鼠标所有权和失败释放保留 | 有序传输、连接身份、OS 注入、坐标映射、权限及 IME |
| `anyremote-text` | UTF-16 上下文、组词与一次性提交模型、严格事务序号、类型化失败及正文脱敏诊断 | 网络授权、原生编辑、客户端输入法与候选界面 |
| `anyremote-windows-text` | 强窗口身份下的异步 TSF 会话、上下文通知、组词与提交、显式撤销和清理结果 | TIP 安装、APP 授权、控制租约、协议与客户端输入法接入 |
| `anyremote-windows-control` | 强窗口/显示器生命周期、事件观测与桌面发现事实、物理几何与版本、显式窗口或显示器 scope 内的串行键鼠控制、联合 reset 与失败清理保留 | APP/桌面授权策略、连接路由、捕获帧绑定、响应失焦/断连、UAC 与 IME |
| `anyremote-windows-session` | 登录强身份、事件驱动的 WTS 事实、显式连接/断开/锁定请求、保留进程强身份的目标用户启动 | 远端授权、RDS provider/IDD、APP 归属、凭据、恢复日志与本机锁态策略 |
| `anyremote-windows-audio` | 进程树音频、默认/指定麦克风、系统语音处理、事件取消和设备变化通知 | 编码、播放、虚拟麦克风、同步、网络缓冲与用户授权 |
| `anyremote-windows-webauthn` | 类型化创建/认证请求、原样 clientData、原生认证器选择、取消、原始结果字节 | 可信请求来源与 RP 策略、服务端签名验证、MS-RDPEWA、会话通道和产品代码签名 |
| `anyremote-tmux` | Linux 上的 tmux Control Mode、pane 输入输出与状态快照、tmux PTY 附着、明确 detach/reap | 认证、网络、控制端租约、终端渲染与完整状态恢复、布局与会话结束策略 |

## 命名与平台边界

Windows 原生实现使用 `anyremote-windows-*`，公开 API 中的 HWND、D3D11、WASAPI 与系统 WebAuthn 语义不隐含跨平台承诺。`anyremote-input` 保持平台无关，只提供输入状态和所有权模型；Win32 消息解析不调用 Windows API。

`anyremote-tmux` 按其实际能力命名，当前仍只在 Linux 导出 `linux` 模块。Control Mode 与 PTY 附着都围绕同一个 tmux socket/session：前者访问受管理 pane，后者转发完整 tmux 前端。`Pty` 只能由 tmux 附着获得，没有独立创建 PTY 或启动任意命令的公开入口，因此本次不拆通用 PTY 包，也不新增终端抽象层。

这些包尚未发布，重命名后使用新包名和 Rust crate 路径，不保留旧名转发包。Terminal Demo 仍叫 `anyremote-terminal-demo`；它的服务名、socket 名及协议标识属于演示程序，不随基础库重命名。

## 内部应用层 crate（`AGPL-3.0-only`，`publish = false`）

除上述 11 个 MIT 公共基础库外，`crates/` 下还包含 6 个设置 `publish = false`、采用工作区 `AGPL-3.0-only` + 商业双授权的产品内部共享包，供跨平台客户端与宿主机复用：

| crate | 职责与边界 | 主要消费方 |
| --- | --- | --- |
| `anyremote-session` | QUIC mTLS 会话传输、配对、线协议（控制/输入/`ARV2` 视频/`ARO2` 音频/`ARC1` 剪贴板）与附着状态 | `apps/windows-host`、`apps/debug-client`、`apps/desktop`、`anyremote-client-*`、`anyremote-host-*` |
| `anyremote-audio-pipeline` | 平台无关的 48 kHz 立体声音频处理栈：`AudioReorder`（`ARO2` 去重重排与丢包计数）、`AudioStreamDecoder`（Opus/PCM 解码、PLC 与淡入）、`Opus10Packetizer`（统一 192 kbps CBR 240B 打包）、`SilenceGate`、`PcmQueue` 及 WSOLA `AdaptivePacer` | `apps/windows-audio-render`、`anyremote-client-macos`、`anyremote-host-macos` |
| `anyremote-client-core` | 平台无关客户端核心状态机：`ClientCore`、`ClientInputBridge`、`Ime` 文本租约、`FrameQueue`（IDR 抢占与积压丢帧）、`directory_projection`、视口裁剪及 `platform` trait | `apps/debug-client`、`apps/desktop`、`anyremote-client-macos` |
| `anyremote-host-core` | 平台无关宿主机策略与接口：`SessionAuthority`、`StaticRefinement` 静态帧渐进细化、`MediaPolicy` 与宿主错误/权限类型 | `apps/windows-host`、`apps/desktop`、`anyremote-host-macos` |
| `anyremote-client-macos` | macOS 原生客户端运行时：VideoToolbox 硬解、Metal 渲染器（纹理复用/Alpha 缓存）、AppKit 窗口与 `NSTextInputClient` 原生 IME、CoreAudio SPSC 音频管线、剪贴板与睡眠/显示热插拔监控 | `apps/desktop`（macOS） |
| `anyremote-host-macos` | macOS 原生被控宿主机：ScreenCaptureKit 采集、VideoToolbox 编码、CoreAudio 虚拟麦/系统音频、CGEvent/Virtual HID 输入注入、`MacSessionAuthority` 与应用启动目录 | `apps/desktop`（macOS） |

`anyremote-session` 是正式应用内部协议包，设置 `publish = false`，不属于上述公共基础库。它结合实际 QUIC 通道管理会话与附着状态，并由 `apps/windows-host`、`apps/debug-client` 及 macOS 客户端/宿主机共同使用。调试客户端直接展示协议调用、状态和可交互画面，入口见 [远程调试](remote-debug.md)。产品客户端可按 [Windows 客户端接入契约](windows-client-integration.md) 并行接入；公共库能力、host 接线与原生验收在该文档中分别列明。

`anyremote-windows-session` 只返回经验证的 Windows 登录身份与事实，不把 WTS 连接成功当作远端授权。`apps/windows-session-host` 协调特权连接和恢复日志，`apps/windows-session-provider` 与 `drivers/windows-remote-display` 承担平台接入，交互用户 `windows-host` 用 Windows Job 管理配置启动的 APP。它们属于应用层，不因每项内部状态而新增公共 crate。详细边界与入口见 [Windows 会话与 APP](windows-session.md)。

`apps/windows-input-broker` 是不发布的私有 High 桌面输入助手。它通过显式本机安装接入 standalone Medium host，协调模式从受保护的配置中选择相同的助手。High 助手持有完整桌面输入控制器，APP 输入、网络与媒体由 Medium host 管理。真实 UAC 启动、Hello 前取消、High／Medium 目标输入与画面、跨窗口持键、异步分离及持键断连清理已通过，最终增量静态复审无剩余高／中严重度发现。协调器与助手组合的原生验收、High OLE 的进度及安装和退出证明见 [高完整性输入助手](windows-input-broker.md)。

host 将 WGC、GPU 合成和编码放在同一个受监督的媒体子进程，主进程保留窗口强身份、APP 目录、输入与映射验证。这个边界处理已复现的 CaptureService 同步关闭死锁，保持同设备 GPU 图像协同；它属于应用层故障策略，不把进程管理或私有 IPC 加入公共捕获库。故障后不自动重建以免继续遗留服务端资源，具体期限、状态与验收见 [关闭死锁诊断](capture-service-deadlock.md)。

应用内按状态所有者分模块：客户端的 `ClientCore` 管理协议与附着，`InputState` 管理输入握手，`VideoView` 管理实际呈现的图像及映射；host 的 `family::Catalog` 管理 APP 授权与窗口归属，`ActiveAttachment` 管理视图输入清理，`ViewResources::{Window,Desktop}` 各自持有匹配的输入与媒体资源，类型上不能组合错配。broker 桌面视图只保留远端控制引用，长期 supervisor 在视图退休后继续等待原生清理，并阻止另一控制器提前接管。每个变体将 stream 放在最后，保证输入清理/隔离先于媒体退休；原 `ViewStream` 模块已移除。父进程的 `WindowStream` / `DesktopStream` 仅保留强身份和输入映射。媒体子进程的 `MediaStream` / `MonitorMedia` 拥有各自捕获与 GPU 图像，共用 `MediaDelivery` 的单帧发送背压和有界编码线程。它们目前保留为私有模块，不因代码拆分新增公共 crate。公共控制库仍是原生按键所有权的唯一来源，会话层只保存控制租约。

公共 `DisplayTracker` 仍通过事件掌握显示生命周期；`observe_displays()` 只返回无生命周期 ID 的 `DisplayObservation`，不能创建输入目标。媒体子进程使用后者，不在 WGC 线程增加显示通知 HWND。子进程显示读取失败，以及捕获启动或帧读取失败后确认的拓扑改变，均退休 scene 并保留原始诊断；未变拓扑上的捕获失败及编码器/包错误仍属媒体故障。编码完成的观察错误保留类型并归还 credit。`KeyboardBackend::ensure_owned_up` 默认仍检查目标，只有 Windows 桌面控制覆写为原活动桌面的释放检查；APP 语义不变。

类型化 `ViewTarget` / `ViewMapping` 区分窗口和显示器；切换先清理旧 attachment，再保留同连接、Windows 登录和 APP 实例建立新视图。host/协调器以 `--desktop`（启动脚本 `-Desktop`）单独授权完整普通权限桌面交互，包括运行对话框、任务栏与 launcher 列表外的 APP；launcher 限制仍只约束协议启动命令，普通 UIPI 边界不变。

2026-10-29 已完成普通桌面切换与 OLE message-only 捕获／安全取消检查点：`ANYREMOTE-LAB` console 软件回环的同一冻结二进制通过八项桌面检查、两组各 20 项 OLE 检查及 36 项回归，共 84 项；实际 Claude Opus 5.5 Extra 英文静态审查已完成，见 [项目记录 58](../.agents/project-memory/58.md) 和 [OLE 验证记录](remote-debug.md#桌面-ole-验证记录2026-10-29)。后续独立协调器快照另通过启动失败后的正式 Recover，以及 provider／IDD 桌面接管、持 Shift 归还等九项检查，并在正式 Stop 后独立确认原 APP 保留；范围见 [项目记录 59](../.agents/project-memory/59.md) 和 [会话验收](windows-session.md#验收)。后续配套 Windows 产品构建已在两台隔离 VM 验证四窗口呈现、两窗口独立输入、授权 APP 声音和显式剪贴板／文件交换。当前版本的支持范围、双机证据和未完成项见[Windows 客户端接入契约](windows-client-integration.md)和[附加通道](windows-client-channels.md)。

## 公共 API 约定

每个包有独立 metadata、MIT 文件、README、变更记录、rustdoc 和示例。公共条目缺文档会导致编译失败。当前版本为 0.1.0，尚未承诺稳定 API；后续不兼容修改提升 0.x minor，兼容修复提升 patch。发布前单独检查包名、版本和 crates.io 状态。

窗口、Windows 会话、图形、视频、原生文本、音频和认证仅在 Windows 导出运行接口；tmux 在 Linux 导出运行接口，使用调用方的 Tokio runtime 和系统 tmux；input 和 text 模型无平台依赖。Windows 目标为当前完整功能系统，未加入旧系统回退层。MSRV 声明为 Rust 1.88；workspace 锁定依赖供开发/CI 复现，公共库依赖仍使用兼容版本范围。

库不启动全局 runtime、不引入轮询计时器、不擅自启动提权助手、不改变设备默认设置。阻塞 API 明确标注，回调不承担未界定的后台队列。源关闭、设备变化、取消、输入同步失败与系统错误可由调用方区分；系统错误保留原始 HRESULT 和错误链。

捕获线程拥有 COM 生命周期，输出纹理自有；音频线程持有源进程句柄和取消事件；WebAuthn 操作持有请求字节和取消 ID；键盘通过批次号与 epoch 区分发送快照和后续意图。不得用 `Drop` 替代需要系统交互的输入释放或声称原生认证 UI 已取消。

WGC 捕获对象的创建线程还必须处理 Windows 消息。VM 对照中，仅用 channel 阻塞等待可以收到帧，却收不到源关闭；单独保留被捕获窗口的 UI 消息循环仍不足，捕获线程接入消息循环后关闭通知通过。无消息循环的测试还记录过 `GraphicsCapture.dll_unloaded` 异常退出，因此示例和 API 明确要求保持消息循环与资源释放次序。[WebRTC 的 WGC 测试也强调窗口消息循环对关闭事件的重要性](https://webrtc.googlesource.com/src/+/a05e955d17705b25691ef6cfc081f2e2ce921e4b/modules/desktop_capture/win/wgc_capturer_win_unittest.cc)；本项目对捕获线程的要求来自本轮 VM 对照。

## 图形、捕获与视频的状态协同

`anyremote-windows-graphics` 持有 D3D11 设备、即时上下文锁和私有字段的自有图像。`capture` 和 `video` 同向依赖它，应用创建一个 `Arc<Device>`，通过 `Capture::start_with_device` 与编解码器共用。捕获不再保留另一套设备/纹理模型；已有 GPU-PV 捕获同步仍在 WGC 适配层。图像复制后脱离捕获池或解码器样本池，消费者持有图像不会阻塞这些池回收。

`anyremote-windows-video` 管理 H.264 参考帧、序列、时间、编码代际和恢复。编码前可以丢弃过时原始帧；编码后丢包要请求关键帧，解码器发现序列缺口会等待完整 IDR。观察到有效新代后永久拒收旧代，即使新代首帧解码失败也不会回滚。窗口身份、布局版本和编码代际仍由应用关联；窗口平移无需重建编码器，尺寸/配置变化则通过严格递增 generation 重建。

每次编解码只接收一帧并返回对应结果，以可变借用形成背压，无隐藏帧队列。异步原生事件单槽等待支持取消和期限；同步 COM/GPU 调用无法强制中断，期限不冒充驱动调用的硬上限。硬件编码器初始化失败会明确返回；软件路径由调用方显式选择。D3D11 解码输出证明 GPU surface 路径，不单凭它声称实际硬件解码。

颜色为 BT.709 limited NV12/H.264 4:2:0，奇数可见尺寸通过边缘填充编码并在解码后裁剪。透明度在 GPU 上判断是否全不透明；否则视频库返回独立、完整的原始 R8 plane，并恢复预乘 alpha。内部会话层在线上选择 LZ4 或原始数据；公共视频库不绑定线协议，当前没有稀疏 alpha 分块。窗口/交换链/APP 与桌面合成属于应用层，独立视频验收入口在 [Video Demo](../demos/video/README.md)。

## 其他预研模块的边界

窗口观测和 Windows 输入放在同一个 `anyremote-windows-control`：两者共享 `TrackedWindow`，避免各包分别保存 HWND 生命周期、DPI 和目标资格。它依赖 `anyremote-input` 的接收状态机，不复制键盘所有权。捕获继续独立，只由应用将其源和帧关联到同一窗口身份；编解码、传输仍不进入控制包。

公开的 `WindowTracker::discover` 返回有界桌面观察、原生 owner/root/z-order/style 事实及无法读取的条目，不决定 APP 归属。`InputController::set_targets` 接收同一 tracker 的显式强窗口身份；增加成员保留 epoch，删除成员先联合释放并使其失同步，失败时保留原 scope 和未释放的输入。一个 family 共用原有接收器与按钮所有权，不按表面另建控制器。host 的 `--window` 只授权指定 root 及同进程 owner/menu 后代；`--app-window` 额外保留进程生命周期授权其独立顶层窗口。配置启动的 APP 则持有自己的 Windows Job，允许经过 Job 归属验证的跨进程窗口家族。这些都是内部应用策略，不把 PID 等同通用 APP；跨进程目录归属也不自动扩大底层 `BeginClick` 的同进程 owner 范围。

需要协调的状态有三个不同层次：窗口 `WindowId` 防止句柄复用；位置/布局/输入版本判断当前几何是否可用；连接内部的键盘 epoch 与批次号管理远端持键，鼠标也携带同一 epoch。它们不能互相替代。普通平移不改变布局版本，已投递的原生事件仍使旧输入几何失效；新 reset 会联合清理键盘和鼠标。输入控制器每个进程/桌面仅允许一个，失败 UP 保留，Drop 后未清理完的状态转入隔离记录并阻止接管。具体线程、事件交错和原生注入限制见包 README。

`DisplayTracker` 在调用线程的消息循环中接收显示变化，并返回带 `DisplayId`、拓扑 revision、物理范围、DPI 和显示器事实的强身份；拓扑变化使旧身份和映射失效。零显示器是可恢复的空目录，原生观测或几何错误退休旧身份但允许后续恢复；仅身份或 revision 耗尽永久关闭 tracker。相关移除/恢复和错误恢复已有单元回归，拓扑变化的端到端链路仍待验收。`DesktopInputController` 复用现有接收器、按钮所有权和失败清理隔离，允许普通桌面的非客户区及前台 APP 切换，不引入第二套 SendInput 状态机，也不绕过 UIPI。输入释放不依赖旧映射仍有效。捕获子进程重新枚举原生显示器并核对事实，不能把两进程的 HMONITOR 或 tracker ID 当作共同身份。

| 模块 | 后续适合的拆分 | 本批未直接打包的原因 |
| --- | --- | --- |
| 音频编码与呈现 | Opus 适配、音频播放，按时钟/缓冲状态划分 | D3D11 图像/转换和 H.264 已抽取；视频窗口、交换链与 APP/桌面合成仍在应用层 |
| TSF 输入法后续 | 管理员 APP 的固定目标 broker 与客户端适配分别接入 | 普通权限远端已拆为 text 模型、Windows 适配和独立 TIP 部署；本机输入法及跨权限入口留待对应阶段 |
| 会话与远程显示 | 会话控制库、WRDS provider 插件、IDD 驱动部署分别管理 | 会话库与应用层协调器已接入；驱动、签名和安装器不作为普通 rlib，仍有已记录的 RDP 接管限制 |
| 更广泛的 APP/桌面归属 | 基于公开 discovery token 扩展应用层策略 | host 已支持显式 root/进程授权及配置启动的 Job APP；显式单显示器桌面往返已通过 VM 软件回环验收，外部 broker 归属仍待实现，启动器策略不固定到基础包 |
| QUIC | 复用 Quinn，应用层只抽象所需通道语义 | 预研同步适配器自带全局 runtime、固定 ALPN、证书名和每 APP 连接约定，不直接作为公共 API |
| 文件/剪贴板与协议 | 消息模型、文件接收状态机和 Windows 剪贴板适配分开 | 预研代码含固定实验限额、同步应答和磁盘 staging 策略，需要结合正式数据通道设计 |

这些是后续抽取边界，不是已实现的占位 crate。预研仍可运行和查阅，未把它的旧协议作为正式版兼容负担。基础库应被独立示例或应用实际调用后，再按依赖顺序继续拆分。

远端文本的接口、控制租约与异步清理边界见 [Windows 远端文本](remote-text.md)。
该文档也记录 2026-10-23 的原生文本、安装清理与控制回归验收，以及尚未覆盖的范围。

host 当前以一个 attachment 合成 root 与关联弹层，再交给现有视频库编码；每帧携带按 z-order 排列的 surface 身份与几何，合成没有 CPU 读回。应用限额为目录 256 个窗口、family 64 个输入目标、16 个可见 surface、64 条只含元数据的历史映射；画布每轴最多 16384 像素、BGRA 最多 256 MiB。它们属于 host/内部协议，不是公共图形库的能力限额。

## 验证入口

```powershell
cargo fmt --all --check
cargo fmt --manifest-path apps/desktop/src-tauri/Cargo.toml --all --check
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
$env:RUSTDOCFLAGS = '-D warnings'
cargo doc --workspace --no-deps
./scripts/Test-PublicCratePackages.ps1
```

普通检查不录制麦克风、不抓取用户窗口、不显示认证选择器。捕获真实像素测试只在 `ANYREMOTE-LAB` 活动桌面运行，创建并关闭自己的窗口；验证池关闭后帧仍可读，以及缩放后的完整尺寸与颜色。隐藏但未激活的 Windows desktop 曾返回零尺寸，不能作为该测试的替代环境。

窗口控制包的普通测试在未激活的独立 desktop 创建自己的窗口，验证身份、事件通知、平移/布局版本、RTL 几何和销毁；不发送真实输入。`cargo run -p anyremote-windows-control --example observe -- DECIMAL_HWND 30` 是指定窗口的观测入口。真实键鼠验收入口为 `input_fixture` example，严格限定实验 VM 的交互桌面，以自有窗口收到的原生消息验收联合释放和旧 epoch 隔离。

WebAuthn 的历史真实 Hello/1Password 成功属于预研证据；本批自动检查不冒充新库的完整认证验收。音频实际设备变化、麦克风信号和默认设备切换也需要结合后续应用验收，单元测试只证明取消与错误分类等限定行为。

## 本批验证记录（2026-10-09）

- Windows Rust 1.98.1：22 项单元/公开 API 测试、4 项文档示例检查通过。两个真实平台测试默认忽略，单独放到实验 VM 执行。
- `ANYREMOTE-LAB`：窗口捕获、缩放后新增区域的像素、源关闭通知、自有 GPU 帧在窗口和捕获对象关闭后读回通过；进程音频的初始化、提前取消、重新打开和目标进程退出通过。测试只操作自有测试窗口/进程，结束后确认无残留测试进程。
- Rust 1.88 的全部 target 编译、严格 Clippy、rustdoc 和四个包解包后的独立构建通过。CI 已包含 Windows 检查、最低 Rust 版本以及 Linux 可移植模块检查；本地尚未执行 Linux 检查。
- 本机证据保存在忽略目录 `artifacts/crates-20261009/`，包括 `capture-vm-resize-test.json` 与 `audio-vm-test.json`。库与示例不依赖这些文件。

这些结果确认了抽取后已覆盖的资源和状态语义，不能替代后续产品中的编码、传输、真实认证、麦克风信号和完整 APP/桌面切换验收。

## 包重命名验证（2026-10-13）

- Windows workspace 的全部 target 测试、文档示例、严格 Clippy、严格 rustdoc、Rust 1.88 编译及五个公共包的打包后独立构建通过。
- Linux workspace 测试和严格 Clippy 通过，包含隔离 tmux server 上的 pane 输入/快照与 detach/reap 集成测试；`anyremote-tmux` 打包后在 Linux 独立构建通过。
- 独立消费者 `experiments/shell-preview` 的全部 target 编译、严格 Clippy、无默认 feature 构建和研究快照导出脚本的依赖过滤检查通过。两个 lockfile 没有升级外部依赖。
- 修正捕获测试的 crate 文档与平台条件属性顺序，使非 Windows 构建继续满足 `missing_docs`。本次没有重跑需要实验 VM 的 Windows 捕获/音频设备测试，也没有执行真实认证或重新导出预研快照。

## 窗口控制与接收端验证（2026-10-13）

- 新增 `anyremote-windows-control`，并在 `anyremote-input` 添加接收端；Windows workspace 累计 50 项测试、7 个文档示例通过。窗口测试使用未激活的隔离 desktop；15 项新增接收端测试覆盖部分插入、失败释放、旧批次隔离、布局变化后的原始 UP 和新 reset。
- Windows 严格 Clippy/rustdoc、Rust 1.88 全 target 编译、六个公共包解包后的独立构建通过；Windows 控制包从打包后的 input 依赖构建。Linux 的 input 30 项测试、严格 Clippy 和整个 workspace 全 target 编译通过。
- `ANYREMOTE-LAB` 交互桌面使用本轮新构建的 `input_fixture`。真实 F24 DOWN/UP 为 3/3，鼠标 DOWN/UP 为 2/2；capture 取消先于清理 UP，旧 epoch 不影响新持键，同一几何可继续已经取得 capture 的手势。故意拒绝取消后，失败按钮保留、Drop 后阻止新控制器、显式恢复后重新接管均通过。
- 精确鼠标验收发现端点线性插值造成 1 像素偏差，已改为选择目标像素对应的绝对坐标整数区间。最终两次输入的物理坐标 `(153,198)`、客户区坐标 `(60,60)` 均与请求完全一致；输入记录仍一次提交，不加入等待计时器。
- 最终证据在忽略目录 `artifacts/windows-control-20261013/run-06/`：退出码 0、stderr 为空、键鼠所有权归零、任务移除且无测试进程残留。早期启动目录权限和隐藏测试窗口导致的失败也保留记录；没有改变正式输入的桌面/前台校验来绕过它们。`run-01/cleanup.json` 记录早期遗留测试任务的清理。

这批不包含产品连接编排、UAC 注入、IME、视频编码或完整客户端。`SendInput` 的目标检查与系统投递无法原子绑定，且取消消息不是任意 APP 已消费 DOWN 的确认；公共文档明确这些边界，不把测试窗口的回执推广为所有 APP 的保证。

## 图形与视频验证（2026-10-13）

- 新增 `anyremote-windows-graphics` 和 `anyremote-windows-video`，迁移 capture 共享设备/图像。Windows workspace 累计 75 项测试、9 个文档示例通过；新增的 12 项 GPU 测试和 13 项视频测试覆盖实际 WARP 图像/软件 MFT、资源持有、精确 alpha、上下文并发、取消、丢帧与跨代恢复。另有两个需要 VM 的历史测试默认忽略，其中捕获测试本轮单独执行通过。
- 严格 Clippy/rustdoc、Rust 1.88 全 target、Linux workspace 全 target 编译、八个公共包解包后的独立构建通过。`experiments/shell-preview` 作为独立捕获消费者全 target 编译通过，其 lockfile 只新增图形依赖，没有升级外部版本。
- 主机 NVIDIA H.264 MFT 和显式软件编码各完成 48 帧、四个尺寸代际的往返；该测试图样最大 RGB MSE 分别约 1.200、1.056，alpha 每字节一致。真实编码测试发现 ForceKeyFrame 的原生参数类型问题，已改为 API 要求的 unsigned integer，并验证输出实际 IDR；没有通过放宽断言掩盖问题。
- `ANYREMOTE-LAB` 显式软件链路完成 8 次 F24 输入→源窗口 WGC→H.264→DXGI 显示→第二个 WGC 的九点实际像素验收，覆盖 `641×361` 到 `803×451` 的新边缘。源关闭、输入释放、测试任务移除、无测试进程残留均通过。迁移后的捕获自有帧测试也验证缩放、关闭与关闭后读回。
- 本轮 VM 硬件编码没有通过：注册的 NVIDIA MFT 在激活时返回 `0x8000FFFF`，独立 synthetic 同样失败。AppSandbox 仍配置 RTX 5090 分区，guest 视频控制器枚举未列出 NVIDIA；这些证据不足以断言根因。本轮没有改变 VM 配置或现有服务，也没有静默降级。
- 验收入口、详细结果及本机证据链接见 [Video Demo](../demos/video/README.md)，证据保存在忽略目录 `artifacts/windows-video-20261013/`。本轮未做真实 GPU reset 故障注入、网络拥塞、自适应码率、音画同步或完整产品客户端验收；透明内容目前使用完整未压缩 alpha plane。

## Windows 软件 H.264 解码验证（2026-11-23）

- **从有效关键帧恢复。** GitHub Windows 上，持续解码的实例已经输出图像，全新实例收到同一个 IDR 后却要求更多输入。公开恢复测试也在时间戳为零的首帧遇到同一结果。第三次失败保留了 runner 实际提交的 364 字节合成 IDR。FFmpeg 独立解出了 64×64 图像，NV12 像素 SHA-256 为 `2e88ee8ecc021036cd613336f0e3580fd41501773a3ed80f54e507d3cb26d1dc`。[首次失败](https://github.com/vilicvane/anyremote/actions/runs/45059832908/job/137323050442) · [公开恢复测试](https://github.com/vilicvane/anyremote/actions/runs/45063869606/job/137335596708) · [含完整合成帧的日志](https://github.com/vilicvane/anyremote/actions/runs/45066724452/job/137344440177)
- 本机将单个测试进程限制在两个逻辑处理器，并在其中并行运行四份独立的软件解码测试，两份在首轮收到同一个 378 字节的合成 IDR 后失败。该帧包含 SPS、PPS 和一张 80×64 编码图像。再次用固定字节重放，Windows 成功输出时，首帧的全部 7,680 字节 NV12 像素与 FFmpeg 解码结果一致。只改首帧标记或设置单个解码工作线程仍能复现。原码流和逐帧校验值见本机 `artifacts/ci-windows-b241e8e/codec-affinity-01/`。
- **迟到的输出。** 在 80 个新实例的对照中，有 12 个首次取图得到 `MF_E_TRANSFORM_NEED_MORE_INPUT`。不再提交数据，稍后从这 12 个实例都取回了原时间戳和完整的首帧像素。后续 P 帧也能出现这种时序。该微软软件解码器没有提供异步变换的输出就绪事件；它可以在 `ProcessOutput` 返回后继续持有输入。[微软对同步与异步变换的说明](https://learn.microsoft.com/windows/win32/medfound/asynchronous-mfts)
- 正式同步软件路径遇到这一返回值时，为已提交的样本注册一次释放通知，并放下调用方的引用。收到通知后只再请求一次输出，仍核对原时间戳、NV12 格式及尺寸。等待沿用本次调用的取消信号和绝对期限。正常立即出图的帧直接返回。[微软样本释放通知](https://learn.microsoft.com/windows/win32/api/mfidl/nf-mfidl-imftrackedsample-setallocator)
- 两个逻辑处理器上并行四个解码器重放时，runner 原包的 400 次输出中有 67 次经释放通知取回。80×64 预测帧序列的 3,200 次输出中有 114 次经过通知，1280×720 动态序列的 640 次输出中有 50 次经过通知。三组均逐帧核对了原始时间戳与独立解码的 NV12 像素。后两组包含真实 P 帧和从第二个 IDR 重新开始的解码，尺寸不符的对照继续报错。原始日志在 `artifacts/ci-windows-b241e8e/codec-affinity-01/candidate-92335a7/`。本机 `roundtrip` 示例也分别通过软件解码和 NVIDIA 编码至 D3D11 NV12 输出的硬件回环。
- **输入缓冲区。** 该解码器要求至少 4,096 字节的缓冲区，旧代码只为这个输入请求了 378 字节。编解码两端现按各自输入流报告的容量和对齐分配内存，传入的有效长度保持为原码流长度。相同八帧重放中，原分配在 80 个新实例中失败 24 次，按系统要求分配后仍失败 23 次。[微软输入缓冲区约定](https://learn.microsoft.com/windows/win32/api/mftransform/ns-mftransform-mft_input_stream_info)
- **流声明尺寸与 SPS 不符。** 在 `17fb368` 的另一项测试中，声明为 128×64 的解码器收到了 64×64 的帧。Windows 在首次请求输出时返回 `MF_E_TRANSFORM_NEED_MORE_INPUT`，解码器拒绝了该帧。`9889090` 将这个结果归入“一个完整访问单元没有产生一帧”的协议错误，并保留原始 HRESULT。输出尺寸、时间戳、像素和错误后的解码状态仍有各自的断言。这个返回值本身无法判断 SPS 尺寸。[尺寸负例日志](https://github.com/vilicvane/anyremote/actions/runs/45062183883/job/137330344252)

## 窗口家族与输入 scope 验证（2026-10-13）

- 控制包新增公开 desktop discovery 事实与 `set_targets` 协同；host 私有 APP 目录、单 attachment 多 surface GPU 合成和逐 surface 输入映射已接入正式 QUIC 链路，没有新增公共合成或 APP 策略 crate。WARP 合成测试覆盖层序、预乘 alpha、裁剪、透明空隙、输出独立持有与限额。
- 最终 Windows workspace 全 target 测试、文档示例、严格 Clippy/rustdoc、Rust 1.88 检查通过；Linux session/client 测试与 workspace 严格 Clippy 通过。控制库与 input 的联合打包及解包后的独立构建通过。
- VM 窗口家族 `run-05` 的 9 项检查通过，两端退出码 0；旧远程回归 `run-06` 的 15 项通过。独立 input-scope `run-03` 验证范围切换、释放失败保留与隔离恢复，鼠标 DOWN/UP 各 4 次，结束所有权归零。
- `Test-RemoteWindowFamily.ps1 -ViewerFocus` 的 `run-07` 共 12 项检查通过，包含菜单和模态框关闭后，先呈现超过清理映射上界的新画面、再自动建立新 epoch；两端正常退出。入口及详细记录见 [远程调试](remote-debug.md#窗口家族实现与验收同日)。
- 最终二进制的 `run-08` 再次通过原有 15 项切换、断连和输入释放回归。

这些成功结果不构成 Windows CaptureService 源关闭死锁的修复。故障仍可能阻塞原生 actor 与退出；保留原始转储和诊断，未重启服务或用延时规避来声称解决。
