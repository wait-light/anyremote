# 跨平台、高性能、可复用的解耦与 Trait 架构设计

## 1. 背景与目标

当前正式版 `main` 已建立完整的 Windows 应用级远程桌面与整桌面闭环，但运行期能力（窗口呈现、编解码、输入抓取、剪贴板、音频、壳层集成）均耦合在 Windows 实现中。本设计文档定义 AnyRemote 面向多平台（Windows、macOS、Linux 及后续其他终端）的**高性能解耦分层、Trait 契约体系、协议演进与分阶段迁移方案**。

### 设计目标

1. **一次编排，多端复用**：将协议会话、窗口目录、附着切换、输入所有权握手、帧队列与背压编排沉淀为无 OS 依赖的 Rust 核心库，避免为每个新平台重写复杂状态机。
2. **零拷贝、零多余分配、事件驱动**：热路径（视频解码→合成→呈现、音频 PCM、高频指针/键盘）禁止 CPU 像素回读、禁止无界队列、禁止轮询计时器、尽量避免堆分配与动态分发。
3. **控制端与被控端对称解耦**：优先打通多平台客户端（macOS/Linux 控制 Windows 宿主机），同时为宿主机侧（未来 macOS/Linux 被控端）建立对称的 Trait 与进程隔离边界。
4. **良好的 Trait 工程性**：拒绝“上帝 Trait”，按**热路径静态分发 + 冷路径对象安全可插拔组合**分层，确保任何子系统均可独立 Mock、独立测试、按平台能力裁剪。
5. **保持双层授权与既有约束**：
   - `crates/anyremote-windows-*` 及未来平行新增的 `crates/anyremote-macos-*`、`crates/anyremote-linux-*` 继续作为独立公共基础库（MIT），保留各平台原生语义；
   - 新增内部编排层 `crates/anyremote-client-core`、`crates/anyremote-host-core` 与 `crates/anyremote-session`、`apps/*` 一并归属应用层（`AGPL-3.0-only` + 商业双授权，设置 `publish = false`）；
   - 不引入预研目录（`research/`、`research-macos/`）的构建依赖。

### 明确的非目标

- **不做“最低公分母”图形/窗口抽象**：不在 MIT 基础库中强行封装统一的跨平台 GPU Device、Texture、HWND/NSView 或 WGC/ScreenCaptureKit 抽象。
- **不破坏现有 Windows 主链路**：重构按阶段增量推进，每阶段均须保持现有 Windows workspace 与桌面客户端回归通过。
- **不强求所有平台实现全部壳层特性**：虚拟桌面、任务栏分组、SMTC、JumpList、MS-RDPEWA Passkey 等属于可选扩展，通过能力协商与可插拔 Trait 按需启用。

---

## 2. 核心设计原则

1. **热路径静态分发，冷路径对象安全（Static Hot Path / Dynamic Cold Path）**
   - 视频管线（`GraphicsContext` + `VideoDecoder` + `VideoPresenter`）通过**关联类型**紧密配对并采用泛型静态分发，确保 GPU 纹理零拷贝传递、无虚表开销。
   - 音频、剪贴板、壳层集成、虚拟桌面、Passkey 等低频或独立线程子系统全部设计为**对象安全（`dyn`-compatible）**，通过 `ClientServices` 按需注入，既方便裁剪也便于单元测试。
2. **结构化错误分类，而非一刀切 `anyhow::Error`**
   - 平台 Trait 统一返回结构化 `PlatformError`，明确区分 `DeviceLost`、`SurfaceLost`、`PermissionDenied`、`Cancelled`、`Unsupported`、`Transient` 与保留原始诊断链的 `Native`，使 `ClientCore` / `HostCore` 能做出确定性恢复（如 GPU 重建、视图重建、权限引导）。
3. **显式背压与纯事件驱动的 VBlank 唤醒**
   - 编解码通过 `&mut self` 实现单帧同步背压；呈现器在交换链繁忙时返回 `PresentOutcome::Busy`，并通过 `EventLoopWaker` 在 VBlank/Drawable 就绪时主动唤醒 GUI 线程，杜绝轮询。
4. **强类型坐标与显式线程亲和性**
   - 用 NewType 严格区分 `SurfacePx`（局部物理像素，全平台通用）与 `VirtualScreenPx`（可选全局桌面像素，兼容 Wayland 等不暴露全局坐标的系统）。
   - 在 Trait 签名上明确 `Send` / `!Send` 边界：GUI 对象（窗口、呈现器、IME）默认 `!Send` 并在主线程构造；解码器、音频、剪贴板要求 `Send + 'static`。
5. **契约可验证（Conformance Suite）**
   - 核心库内置无 OS 依赖的 `NullPlatform` / `MockPlatform` 与泛型契约测试套件，任何新平台实现均可通过统一测试验证背压、错误恢复、持键释放与流换代语义。

---

## 3. 目标 Crate 与分层拓扑

```text
┌─────────────────────────────────────────────────────────────────────────┐
│  产品壳层: apps/desktop (Tauri 2 + React)                                │
│  仅依赖 anyremote-client-core + 当前平台组装器 + 可选 Shell 扩展           │
└───────────────────────────────┬─────────────────────────────────────────┘
                                │
┌───────────────────────────────┴─────────────────────────────────────────┐
│  平台无关编排层 (AGPL-3.0-only, publish = false, 无 OS SDK 依赖)          │
│  ├── crates/anyremote-client-core  (ClientCore, QUIC网络, 帧队列, Traits) │
│  └── crates/anyremote-host-core    (目录, 授权, 视图背压, 会话编排, Traits)│
└───────────────┬─────────────────────────────────────────┬───────────────┘
                │ 实现 Client Traits                       │ 实现 Host Traits
┌───────────────┴─────────────────┐       ┌───────────────┴───────────────┐
│ 平台客户端适配层                  │       │ 平台宿主机适配层                │
│ • anyremote-client-windows      │       │ • apps/windows-host           │
│ • anyremote-client-macos        │       │ • apps/macos-host   (规划)    │
│ • anyremote-client-linux (规划) │       │ • apps/linux-host   (规划)    │
└───────────────┬─────────────────┘       └───────────────┬───────────────┘
                │                                         │
┌───────────────┴─────────────────────────────────────────┴───────────────┐
│ 平台原生基础库 (MIT，各自暴露原生语义，不跨平台强行统一)                    │
│ • anyremote-windows-{graphics,video,capture,control,text,session,       │
│                      audio,webauthn}                                    │
│ • anyremote-macos-{metal,videotoolbox,screencapture,input,ime,audio}    │
│ • anyremote-tmux (Linux)                                                │
└─────────────────────────────────────────────────────────────────────────┘
                ▲
┌───────────────┴─────────────────────────────────────────────────────────┐
│ 平台无关基础层 (已有，演进键码与能力协商)                                  │
│ • anyremote-session (AGPL 内部协议包: QUIC/mTLS/帧协议/能力协商)          │
│ • anyremote-input   (MIT: 输入所有权状态机 + HID 物理键码 + 指针模型)      │
│ • anyremote-text    (MIT: UTF-16 文本事务与严格组词序号)                  │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 4. 共享基础类型：错误、坐标与唤醒原语

放在 `anyremote-client-core`（或共享内部契约模块）中，所有平台适配器共同遵循。

### 4.1 结构化错误分类

```rust
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// 面向核心编排层的结构化平台错误。
/// 核心层按错误类别做确定性恢复，同时完整保留底层系统错误链（HRESULT / OSStatus / errno）。
#[derive(Debug)]
pub enum PlatformError {
    /// GPU 设备重置或适配器切换（需要重建 GraphicsContext、Decoder 与 Presenter）。
    DeviceLost(BoxError),
    /// 目标窗口/交换链已销毁或失效（仅重建该表面资源）。
    SurfaceLost(BoxError),
    /// 缺少 OS 权限（如 macOS 屏幕录制/辅助功能权限、Windows UIPI 拒绝）。
    PermissionDenied { capability: &'static str, source: Option<BoxError> },
    /// 显式取消或达到调用方指定截止期限。
    Cancelled,
    /// 当前平台或硬件不支持请求的模式（如不支持 HEVC 硬件解码）。
    Unsupported(&'static str),
    /// 临时资源不可用，可安全重试。
    Transient(BoxError),
    /// 其余原生系统错误，保留原始错误链用于诊断。
    Native(BoxError),
}
```

### 4.2 强类型坐标与缩放

解决 Windows（左上角原点物理像素、96-based DPI）、macOS（AppKit 左下角逻辑点 + `backingScaleFactor`）与 Wayland（无全局坐标）的语义冲突：

```rust
/// 表面局部物理像素矩形（左上角为原点，全平台 100% 通用）。
/// 用于渲染裁剪、指针命中映射、IME 候选框相对锚点。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 全局虚拟桌面物理像素矩形（左上角为原点，允许负坐标）。
/// 仅作为布局提示；不支持全局坐标的平台（如 Wayland）返回 None。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtualRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 物理像素与逻辑点之间的缩放系数（Windows 150% = 1.5；macOS Retina = 2.0）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayScale(f32);

impl DisplayScale {
    pub fn new(factor: f32) -> Self {
        Self(if factor.is_finite() && factor > 0.0 { factor } else { 1.0 })
    }
    pub fn factor(self) -> f32 { self.0 }
    pub fn from_windows_dpi(dpi: u32) -> Self { Self::new((dpi.max(96) as f32) / 96.0) }
    pub fn to_windows_dpi(self) -> u32 { (self.0 * 96.0).round().max(96.0) as u32 }
}
```

### 4.3 跨线程事件循环唤醒

```rust
/// 线程安全的 GUI 主事件循环唤醒器。
/// - Windows: PostMessageW 到隐藏调度窗口
/// - macOS:   dispatch_async_f / CFRunLoopWakeUp 到主线程
/// - Linux:   eventfd / pipe 写入唤醒
pub trait EventLoopWaker: Send + Sync + 'static {
    fn wake(&self);
}
```

---

## 5. 客户端 Trait 契约设计（`anyremote-client-core`）

遵循“**热路径泛型配对 + 冷路径 `dyn` 可插拔**”的原则，避免把所有能力绑死在一个巨型 Trait 上。

### 5.1 热路径：零拷贝图形与视频管线（静态分发）

通过 `GraphicsContext` 将解码器与呈现器绑定在同一 GPU 设备上（Windows 共享 `Arc<D3D11Device>`，macOS 共享 `MTLDevice + CVMetalTextureCache`），确保硬件解码输出直接上屏零拷贝。

```rust
/// 跨线程共享的平台图形设备上下文（线程安全，支持设备丢失后重建）。
pub trait GraphicsContext: Clone + Send + Sync + 'static {
    /// 平台原生 GPU 帧句柄（D3D11 Image / CVPixelBuffer / DMA-BUF）。
    type Frame: Send + 'static;
    /// 轻量原生表面句柄（不暴露 HWND/NSView 给 core）。
    type SurfaceId: Copy + Eq + std::hash::Hash + 'static;
}

/// 单路视频解码器：独占运行在独立解码 Worker 线程（Send + 'static）。
pub trait VideoDecoder<G: GraphicsContext>: Send + 'static {
    /// 同步单帧解码，通过 `&mut self` 提供天然背压（无隐藏帧队列）。
    /// - 流代际（generation）或编码格式变化时由实现内部平滑重建；
    /// - `alpha` 非空时负责在 GPU 侧恢复预乘 alpha（或绑定 alpha 纹理）；
    /// - `deadline` 仅约束可取消等待，不伪装阻塞驱动调用的硬超时。
    fn decode(
        &mut self,
        header: &VideoHeader,
        bitstream: &[u8],
        alpha: Option<&[u8]>,
        deadline: Instant,
    ) -> Result<Option<G::Frame>, PlatformError>;

    /// 丢包恢复、切换目标或断连时清空参考帧状态。
    fn reset(&mut self);
}

/// 单帧多表面提交目标（支持主窗口 + 关联弹层/菜单同帧零撕裂呈现）。
#[derive(Clone, Copy, Debug)]
pub struct PresentTarget<S> {
    pub surface: S,
    pub crop: SurfaceRectPx,
    pub alpha_composed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented { draw_us: u128, flip_us: u128 },
    /// 至少一个目标表面的交换链/VBlank 繁忙。
    /// 调用方不得阻塞 GUI 线程；呈现器在槽位就绪时必须通过 ready_waker 主动唤醒。
    Busy { will_wake: bool },
}

/// 视频呈现器：独占运行在 GUI 主线程（明确不要求 Send）。
pub trait VideoPresenter<G: GraphicsContext> {
    /// 注册交换链/VBlank 就绪唤醒器（替代轮询计时器）。
    /// Windows 对应 Waitable SwapChain 句柄等待；macOS 对应 CAMetalDisplayLink / addPresentedHandler。
    fn set_ready_waker(&mut self, waker: Arc<dyn EventLoopWaker>);

    /// 将同一解码帧原子提交到一个或多个目标表面（例如 root + popup）。
    /// 实现须先非阻塞检查全部目标槽位，任一繁忙则整体返回 PresentOutcome::Busy。
    fn present_batch(
        &mut self,
        header: &VideoHeader,
        frame: &G::Frame,
        targets: &[PresentTarget<G::SurfaceId>],
    ) -> Result<PresentOutcome, PlatformError>;

    /// 释放指定表面绑定的交换链/图层资源。
    fn destroy_surface(&mut self, surface: G::SurfaceId);
}

/// 图形管线工厂：把 Context / Decoder / Presenter 三者通过同一 G 绑定，支持 DeviceLost 重建。
pub trait GraphicsPipeline: Send + Sync + 'static {
    type Context: GraphicsContext;
    type Decoder: VideoDecoder<Self::Context>;
    type Presenter: VideoPresenter<Self::Context>;

    fn create_context(&self) -> Result<Self::Context, PlatformError>;
    fn create_decoder(
        &self,
        ctx: &Self::Context,
        codec: VideoCodec,
    ) -> Result<Self::Decoder, PlatformError>;
    /// 在 GUI 主线程调用，构造 `!Send` 呈现器。
    fn create_presenter(&self, ctx: &Self::Context) -> Result<Self::Presenter, PlatformError>;
}
```

### 5.2 GUI 线程窗口、输入对账与 IME 契约（`!Send`）

这些接口均仅在 GUI 主线程被调用，直接对接各 OS 原生窗口系统：

```rust
/// 原生映射窗口宿主（GUI 线程独占，不要求 Send）。
pub trait MappedWindowHost<S: Copy + Eq + std::hash::Hash> {
    fn create_surface(&mut self, spec: &SurfaceSpec) -> Result<S, PlatformError>;
    fn update_surface(&mut self, id: S, patch: &SurfacePatch) -> Result<(), PlatformError>;
    fn destroy_surface(&mut self, id: S);

    fn focus_surface(&mut self, id: S) -> Result<(), PlatformError>;
    fn set_cursor(&mut self, id: S, cursor: &CursorShape);
    fn surface_scale(&self, id: S) -> DisplayScale;
    fn surface_client_size_px(&self, id: S) -> Option<[u32; 2]>;
    /// 全局屏幕位置（Wayland 等不支持全局定位的系统返回 None）。
    fn surface_virtual_rect(&self, id: S) -> Option<VirtualRectPx>;

    fn wake_handle(&self) -> Arc<dyn EventLoopWaker>;
}

/// 本地物理按键状态对账与整桌面系统键抓取（GUI 线程）。
pub trait LocalInputAdapter {
    /// 只用于“释放被 OS/IME 吞掉的 UP”对账逻辑，绝不用于合成 DOWN。
    fn is_key_physically_down(&self, key: PhysicalKey) -> bool;

    /// 整桌面模式下按需开启/关闭系统组合键抓取（如 Win+Tab / Cmd+Tab）。
    fn set_system_key_grab(&mut self, enabled: bool) -> Result<(), PlatformError>;
}

/// 原生输入法桥接（GUI 线程，直接对接 `anyremote-text` UTF-16 事务）。
pub trait LocalImeBridge<S: Copy + Eq + std::hash::Hash> {
    /// 同步远端编辑上下文与光标局部矩形，驱动本机候选框跟随远端光标。
    fn sync_remote_context(
        &mut self,
        surface: S,
        active: bool,
        caret_in_surface: Option<SurfaceRectPx>,
    );

    /// 远端失焦、切视图或协议撤销时，强制终止本机未提交组词。
    fn cancel_composition(&mut self, surface: S);
}
```

### 5.3 冷路径与独立子系统（对象安全 `dyn`，可按需裁剪）

以下 Trait 均设计为**对象安全**（无泛型方法、无关联类型），通过 `ClientServices` 结构体按需注入，便于无头客户端、嵌入式客户端和单元测试灵活组装。

#### (1) 音频播放与麦克风采集（无堆分配热路径）
Opus 编解码与 RFC 2198 冗余恢复留在 `anyremote-client-core` 中；平台只负责 48 kHz 立体声 S16LE PCM 的有界设备 I/O：

```rust
/// 固定格式音频输出：48 kHz / 2ch / S16LE。
pub trait AudioOutputBackend: Send + 'static {
    /// 非阻塞写入 PCM；缓冲满时按策略丢弃最旧帧而非阻塞网络/解码线程。
    fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError>;
    fn set_muted(&mut self, muted: bool);
}

/// 麦克风采集回调接收端（使用静态可复用 slice，采集线程零堆分配）。
pub trait PcmCaptureSink: Send + 'static {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16]);
    fn on_device_error(&mut self, err: PlatformError);
}

pub trait AudioInputBackend: Send + 'static {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, PlatformError>;
    fn start_capture(
        &mut self,
        device_id: Option<&str>,
        sink: Box<dyn PcmCaptureSink>,
    ) -> Result<(), PlatformError>;
    fn stop_capture(&mut self);
}
```

#### (2) 懒加载剪贴板与流式虚拟文件（支持大对象、零全量内存缓存）
修正一次性返回 `Vec<u8>` 无法承载 16 GiB 虚拟文件的问题，拆分为小格式 `Bytes` 与大对象流式读取：

```rust
/// 虚拟文件/大对象流式读取器，支持按 64 KiB 分块流式写入 QUIC `ARC1` 流。
pub trait ClipboardChunkReader: Send {
    /// 读取下一块数据到 `buf`；返回 0 表示 EOF。
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, PlatformError>;
}

pub trait ClipboardBackend: Send + 'static {
    /// 发布远端剪贴板元数据（延迟渲染，粘贴时才触发数据拉取）。
    fn publish_remote_offer(&mut self, offer: ClipboardOffer) -> Result<(), PlatformError>;

    /// 读取非文件类常规格式（受协议上限约束，如文本/RTF/HTML/图像）。
    fn read_local_format(&self, format: ClipboardFormat) -> Result<bytes::Bytes, PlatformError>;

    /// 按需打开本机虚拟文件流，避免将大文件整体读入内存。
    fn open_local_virtual_file(
        &self,
        rel_path: &str,
    ) -> Result<Box<dyn ClipboardChunkReader>, PlatformError>;
}
```

#### (3) 可选桌面壳层扩展（按平台能力注入，默认 `None`）

```rust
/// 整桌面模式的专用虚拟桌面/空间管理（使用不透明 u64 Token 保持对象安全）。
pub trait VirtualDesktopExt: Send {
    fn enter_dedicated_space(&mut self, remote_id: &str) -> Result<u64, PlatformError>;
    fn leave_dedicated_space(&mut self, space_token: u64) -> Result<(), PlatformError>;
}

/// 任务栏 / Dock 分组、应用图标、提醒闪烁、系统通知与媒体播放控制。
pub trait ShellIntegrationExt {
    fn set_surface_identity(&mut self, surface_id: u64, app_group_id: Option<&str>, icon_png: Option<&[u8]>);
    fn request_attention(&mut self, surface_id: u64);
    fn post_notification(&mut self, notification: &SystemNotification);
    fn remove_notification(&mut self, notification_id: u32);
    fn sync_media_controls(&mut self, state: &MediaPlaybackState);
}

/// 全局启动器热键。
pub trait GlobalHotkeyExt {
    fn register_launcher_hotkey(&mut self, shortcut: &str) -> Result<(), PlatformError>;
    fn unregister_launcher_hotkey(&mut self);
}

/// WebAuthn / Passkey 隧道（Windows MS-RDPEWA 原生隧道等）。
pub trait PasskeyBridgeExt: Send + Sync {
    fn handle_stream(&self, stream: anyremote_session::passkey::Stream);
}

/// 冷路径与可选扩展的组合容器：任何子系统均可独立替换为 Mock 或置 None。
#[derive(Default)]
pub struct ClientServices {
    pub audio_out: Option<Box<dyn AudioOutputBackend>>,
    pub audio_in: Option<Box<dyn AudioInputBackend>>,
    pub clipboard: Option<Box<dyn ClipboardBackend>>,
    pub virtual_desktop: Option<Box<dyn VirtualDesktopExt>>,
    pub shell: Option<Box<dyn ShellIntegrationExt>>,
    pub hotkey: Option<Box<dyn GlobalHotkeyExt>>,
    pub passkey: Option<Arc<dyn PasskeyBridgeExt>>,
}
```

### 5.4 客户端各平台实现映射

| Trait | Windows 实现 | macOS 实现 | Linux 实现（Wayland/X11） |
| :--- | :--- | :--- | :--- |
| `GraphicsContext` | `Arc<anyremote_windows_graphics::Device>` | `MTLDevice` + `CVMetalTextureCache` | `wgpu::Device` / Vulkan + DMA-BUF |
| `VideoDecoder` | `anyremote-windows-video` (Media Foundation) | VideoToolbox (`VTDecompressionSession`) | VA-API / NVDEC / FFmpeg |
| `VideoPresenter` | DXGI Flip-Model + DirectComposition | Metal (`CAMetalLayer`) + 透明 `NSWindow` | Vulkan / `wgpu` + Wayland subsurface |
| `MappedWindowHost` | Win32 `HWND` + DWM | AppKit `NSWindow` / `NSPanel` | Wayland `xdg_toplevel` / `xdg_popup` |
| `LocalInputAdapter` | `GetAsyncKeyState` + `WH_KEYBOARD_LL` | `CGEventSourceKeyState` + `CGEventTap` | `wl_keyboard` / shortcuts-inhibit |
| `LocalImeBridge` | IMM32 / TSF (`native_ime.rs`) | `NSTextInputClient` (`NSView`) | Wayland `text-input-v3` / IBus |
| `AudioOut` / `AudioIn` | WASAPI (`windows-audio-render`) | CoreAudio / `AudioUnit` | PipeWire / PulseAudio |
| `ClipboardBackend` | Win32 Delayed Rendering + OLE Virtual Files | `NSPasteboardItemDataProvider` + `NSFilePromiseProvider` | `wl_data_device` / XDG Portal |
| `VirtualDesktopExt` | `winvd` / `IVirtualDesktopManager` | macOS Fullscreen Space | 按桌面环境可选 |

---

## 6. 宿主机 Trait 契约设计（`anyremote-host-core`）

宿主机侧采用对称解耦，并**显式兼容进程隔离**（例如 Windows 将 WGC + 合成 + 编码运行在独立受监督媒体子进程以隔离 CaptureService 死锁）。

### 6.1 跨进程可序列化的捕获目标描述符

`HostCore` 不把主进程的原生窗口句柄直接传给媒体管线，而是传递可序列化的 `CaptureTargetDescriptor`（包含验证后的窗口/显示器事实与身份），使 `HostMediaPipeline` 既可进程内直连（macOS/Linux），也可通过 IPC 代理到独立媒体子进程（Windows），编排层对此完全透明。

```rust
/// 强窗口与显示器生命周期观测（主进程持有，参考现有 WindowTracker / DisplayTracker）。
pub trait DesktopObserver {
    type WindowHandle: Copy + Eq + std::hash::Hash;
    type DisplayHandle: Copy + Eq + std::hash::Hash;

    fn poll_events(
        &mut self,
        out: &mut Vec<DesktopObservationEvent<Self::WindowHandle, Self::DisplayHandle>>,
    ) -> Result<(), PlatformError>;
    fn snapshot_windows(&self) -> Result<Vec<ObservedWindow<Self::WindowHandle>>, PlatformError>;
    fn snapshot_displays(&self) -> Result<Vec<ObservedDisplay<Self::DisplayHandle>>, PlatformError>;
}

/// 捕获 -> GPU 合成 -> 硬件编码的零拷贝媒体管线。
/// 关联类型 `CapturedFrame` 仅在实现内部流通，支持进程内直连或独立受监督子进程代理。
pub trait HostMediaPipeline: Send + 'static {
    type CapturedFrame;

    fn configure_target(&mut self, target: &CaptureTargetDescriptor) -> Result<(), PlatformError>;
    fn encode_next_frame(
        &mut self,
        force_keyframe: bool,
        deadline: Instant,
    ) -> Result<Option<EncodedFramePacket>, PlatformError>;
}

/// 远端文本注入宿主。
pub trait RemoteTextHost {
    type WindowHandle: Copy + Eq + std::hash::Hash;

    fn supports_inline_composition(&self) -> bool;
    fn apply_text_command(
        &mut self,
        target: Self::WindowHandle,
        cmd: TextCommand,
    ) -> Result<TextOutcome, PlatformError>;
}

/// 宿主机音频采集（应用进程级或会话级回环）。
pub trait AudioCaptureBackend: Send + 'static {
    fn start_app_loopback(&mut self, process_id: u32, sink: Box<dyn PcmCaptureSink>) -> Result<(), PlatformError>;
    fn start_session_loopback(&mut self, sink: Box<dyn PcmCaptureSink>) -> Result<(), PlatformError>;
    fn stop(&mut self);
}

/// 宿主机权限与会话权威（安全桌面、锁屏、系统授权状态、应用启动）。
pub trait SessionAuthority: Send {
    fn input_desktop_state(&self) -> InputDesktopState;
    fn check_permissions(&self) -> HostPermissionReport;
    fn launch_application(&mut self, req: &LaunchRequest) -> Result<LaunchedApp, PlatformError>;
}
```

### 6.2 宿主机各平台实现映射

| Trait | Windows Host | macOS Host（参考预研边界） |
| :--- | :--- | :--- |
| `DesktopObserver` | `anyremote-windows-control` (WinEvent + DisplayTracker) | `SCShareableContent` + `AXUIElement` + `CGDisplayReconfiguration` |
| `HostMediaPipeline` | 受监督媒体子进程（WGC + D3D11 + Media Foundation） | ScreenCaptureKit + Metal + VideoToolbox |
| `InputInjector` | `anyremote-input` Receiver + `SendInput` / `windows-input-broker` | `anyremote-input` Receiver + `CGEventPost` |
| `RemoteTextHost` | TSF TIP (`anyremote-windows-text`)，完整 inline 组词 | 按能力协商（`AXUIElement` / 输入桥接，受 macOS 系统限制） |
| `AudioCaptureBackend` | WASAPI Process Loopback (`anyremote-windows-audio`) | CoreAudio Process Tap (`CATapDescription`) |
| `SessionAuthority` | WTS + Windows Job + `AnyRemoteServer` 服务 | `CGSessionCopyCurrentDictionary` + 屏幕录制/辅助功能权限报告 |

---

## 7. 协议与输入模型的跨平台演进

### 7.1 键盘身份：`PhysicalKey`（USB HID Usage）+ Win32 兼容层

- **现状问题**：[crates/anyremote-input/src/lib.rs](file:///Users/light/code/anyremote/crates/anyremote-input/src/lib.rs#L53-L61) 的 `KeyIdentity` 强绑定 Windows `virtual_key` + Set-1 `scan_code` + `extended`。
- **演进方案**：
  1. 在 `anyremote-input` 中引入标准 **USB HID Usage ID（Keyboard/Keypad Page `0x07`）** 作为平台无关物理键码 `PhysicalKey(u16)`（与 W3C UI Events `code` 一一对应）。
  2. 提供 `KeyIdentity::from_hid` / `to_hid` 双向映射表：
     - Windows ↔ Windows：协商支持时可附带原始 `win32_hint`，保持零行为回归；
     - macOS / Linux ↔ Windows：两端只对接标准 HID Usage 映射表，N 个平台两两互通无需 $N^2$ 转换矩阵。
  3. **修饰键映射策略（如 macOS `Cmd` ↔ Windows `Ctrl`）放在客户端可配置映射层**，在进入 `anyremote-input::Keyboard` 状态机之前完成逻辑重映射，不破坏状态机的物理持键与 `epoch` 释放语义。

### 7.2 指针、滚轮与触控手势模型

补齐跨平台指针差异（特别是 macOS 触控板像素级惯性滚动 vs Windows 离散滚轮刻度）：

```rust
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollDelta {
    /// 传统鼠标刻度/行滚动（Windows WM_MOUSEWHEEL 120-unit detent）。
    Lines { x: f32, y: f32 },
    /// 高精度触控板像素级平滑滚动（macOS NSEvent hasPreciseScrollingDeltas / Precision Touchpad）。
    Pixels { x: f32, y: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GesturePhase {
    None,
    Began,
    Changed,
    Ended,
    Cancelled,
    Momentum,
}
```

### 7.3 `anyremote-session`：能力协商与依赖净化

1. **净化网络层耦合**：将 [apps/debug-client/src/network.rs](file:///Users/light/code/anyremote/apps/debug-client/src/network.rs#L96-L110) 中直接引用的 `anyremote_windows_exchange::Scope` 替换为 `anyremote-session` 中的平台无关 `ExchangeScope` 与 `ExchangeAction`；将 `microphone::Uplink` 替换为平台无关的 `AudioUplinkPacket`。
2. **握手协商 `PeerCapabilities`**：在 `Hello` / `Welcome` 中显式宣告能力位（`os`、`hid_physical_keys`、`precise_scroll`、`inline_ime_composition`、`clipboard_virtual_files`、`passkey_ms_rdpewa`、`secure_desktop_events`、`per_app_audio`），不支持的能力自动优雅降级。

---

## 8. 线程模型、背压与契约测试

### 8.1 统一并发拓扑

```text
[QUIC Tokio Runtime 线程]
   │  控制消息 / 输入回执 / 目录事件（有界 mpsc + EventLoopWaker::wake）
   ▼
[GUI 主线程 (!Send)] ── 独占 ClientCore + MappedWindowHost + VideoPresenter + LocalImeBridge
   │  视频包投递到有界槽位（MAX_ACTIVE_VIDEO_IN_FLIGHT = 5）
   ▼
[独立解码 Worker 线程 (Send)] ── 独占 VideoDecoder<G>（同步单帧背压 + deadline）
   │  产出 G::Frame（GPU 句柄），经有界槽位 + EventLoopWaker 通知 GUI 线程
   ▼
[GUI 主线程 (!Send)] ── 调用 VideoPresenter::present_batch()
   │  若返回 Busy { will_wake: true }，立即让出事件循环，等待 VBlank 回调唤醒

[音频播放/采集线程 (Send)] ── 独立于 GUI 线程，经有界环形缓冲与 QUIC 音频流交互
[剪贴板流式传输任务 (Send)] ── 在 Tokio 池中按 64 KiB 分块流式读写 ClipboardChunkReader
```

### 8.2 资源释放次序与可测试性

- **释放次序**：视图退休或断连时，必须先完成输入释放与 IME 取消，再销毁视频呈现表面与解码器（与现有宿主机 `ViewResources` 释放次序对称）；不得用 `Drop` 替代需要系统交互的输入释放。
- **内置 Mock 与契约测试套件**：`anyremote-client-core` 与 `anyremote-host-core` 提供 `testing::NullGraphics` / `MockServices` 及泛型契约测试函数（验证 `VideoDecoder` 代际切换与 `reset`、`VideoPresenter` 批处理 `Busy` 不阻塞、`ClipboardBackend` 延迟拉取与分块取消、`LocalInputAdapter` 只释放不合成 DOWN），所有新平台实现直接复用同一套验收基线。

---

## 9. 分阶段迁移路线与验收标准

为控制风险并保持主分支随时可发布，按以下 5 个阶段增量落地：

### Phase 1：抽离 `crates/anyremote-client-core`（无协议破坏）
- **改动**：
  1. 在 `anyremote-session` 中补齐平台无关的 `ExchangeAction` / `ExchangeScope` / `AudioUplinkPacket`；
  2. 新建 `crates/anyremote-client-core`，迁入 `apps/debug-client` 的 `core`、`input_state`、`attachment_switch`、`frame_queue`、`viewport`、`viewport_state`、`window_catalog`、`ime`、`network`；
  3. 落地第 4、5 节的全部客户端 Trait、`PlatformError`、`ClientServices` 与 `testing` 契约测试套件；
  4. `apps/debug-client` 改为实现 `GraphicsPipeline` 与 Windows 适配器的薄壳。
- **验收标准**：
  - Windows 全 workspace 测试、Clippy、rustdoc 与现有 VM 回归零退化；
  - Linux / macOS 上 `cargo test -p anyremote-client-core` 与 `cargo clippy -p anyremote-client-core --all-targets -- -D warnings` 全部通过。

### Phase 2：输入键码、高精度滚轮与协议能力协商
- **改动**：
  1. 在 `anyremote-input` 中新增 `PhysicalKey`（USB HID Usage `0x07`）、`ScrollDelta` / `GesturePhase` 及 Win32 双向映射单元测试；
  2. 在 `anyremote-session` 握手中加入 `PeerCapabilities`，保持对旧版 Windows 端的兼容校验。
- **验收标准**：
  - `anyremote-input` 与 `anyremote-session` 在 Windows / macOS / Linux 三平台单元测试通过；
  - Windows ↔ Windows 持键、失焦 reset、跨窗口组合键回归行为一致。

### Phase 3：解耦 `apps/desktop/src-tauri`
- **改动**：
  1. 将 `apps/desktop/src-tauri/src/remote.rs`、`profiles.rs`、`profile_commands.rs`、`window_layout_store.rs` 从 `#[cfg(windows)]` 中解耦，改为依赖 `anyremote-client-core` 与 `ClientServices`；
  2. 将 `task_view`、`desktop_bar`、`tray_bridge`、`notification_bridge`、`local_server` 收口到 Windows 平台的扩展实现中；
  3. 移除非 Windows 上的 `Directory::demo()` 占位，允许真实加载配置并建立 QUIC 连接。
- **验收标准**：
  - `apps/desktop` 在 Windows 上打包与行为零回归；
  - `apps/desktop` 在 macOS 上可直接编译通过并完成真实配对与目录发现。

### Phase 4：实现 macOS 控制端适配器（`anyremote-client-macos`）
- **改动**：
  1. 基于 AppKit + Metal + VideoToolbox 实现 `GraphicsPipeline`（`CVMetalTextureCache` 零拷贝）与 `MappedWindowHost`；
  2. 实现 `NSEvent` → `PhysicalKey` / `ScrollDelta` 映射、`LocalInputAdapter` 与 `NSTextInputClient` 的 `LocalImeBridge`；
  3. 实现 CoreAudio 播放/采集与 `NSPasteboard` 懒加载剪贴板，并跑通 `anyremote-client-core` 契约测试套件。
- **验收标准**：
  - macOS 客户端直连 Windows 宿主机，完成单应用窗口映射（含透明/弹层）、整桌面切换、中文原生输入法组词、音频播放与剪贴板互通。

### Phase 5（按需）：抽离 `crates/anyremote-host-core` 与多平台宿主机
- **改动**：
  1. 从 `apps/windows-host` 抽离 `anyremote-host-core` 并落地第 6 节宿主机 Trait 与跨进程 `CaptureTargetDescriptor`；
  2. 基于 `research/macos-app-remoting` 预研结论，平行建设 `anyremote-macos-*` 与 `apps/macos-host`。
- **验收标准**：
  - Windows 宿主机全部既有验收用例通过；
  - 新平台宿主机通过独立的协议集成与真机验收。

---

## 实施状态记录（2026-12）

- **Phase 1–3（已完成）**：`crates/anyremote-client-core` 平台抽象与状态机解耦、`anyremote-input` USB HID 键位与精确滚动、`anyremote-session` 能力协商与跨平台配置解锁已合入 `main`。
- **Phase 4（已完成）**：`crates/anyremote-client-macos` 已实现 AppKit 原生窗口与输入视图（`AnyRemoteMetalView`）、VideoToolbox H.264/HEVC 硬解、Metal BT.709 零拷贝渲染（含透明预乘）、CoreAudio `AudioQueue` 播放与麦克风采集 + Opus 编解码、`NSPasteboard` 双向多格式 `ARC1` 剪贴板，以及 `MacEmbeddedClient`（含 `ARV2` 持久化流）接入 `apps/desktop/src-tauri/src/macos_remote.rs`。
- **Phase 5（已完成）**：`crates/anyremote-host-core` 与 `crates/anyremote-host-macos` 已实现 `ScreenCaptureKit`（`SCStream`）零拷贝 `420v` NV12 视频与 48 kHz 立体声系统/应用音频采集、VideoToolbox H.264/HEVC 硬编与码率/GOP 控制、`ARV2` 持久化流、CoreGraphics 键鼠与 UTF-16 IME 注入、`NSPasteboard` 双向 `ARC1` 剪贴板、Tauri 本机被控服务管理（`macos_local_server.rs`），并通过真实 `MacEmbeddedClient` ↔ `MacHostServer` QUIC mTLS + `ARV2` HEVC 端到端集成测试。
