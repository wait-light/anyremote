# AnyRemote 正式开发

## 仓库边界

- 当前目录是正式版的独立 Git 仓库，主分支为 `main`。
- `research/` 是另一个独立 Git 仓库，分支为 `research/windows-app-remoting`，保留全部预研历史。它被当前仓库忽略，不是 Git 子模块或 linked worktree。
- `research-macos/` 是 macOS 预研的独立克隆，分支为 `research/macos-app-remoting`，同样被当前仓库忽略，不是子模块或 linked worktree。源码在其中的 `experiments/mac-remote/`，报告在 `docs/mac-remote-*.md`。
- 默认在当前根目录开发、提交；Windows 旧预研使用 `research/`，macOS 预研使用 `research-macos/`。修改预研时显式使用对应工作目录和 `git -C research ...` 或 `git -C research-macos ...`，避免向错误仓库提交。
- 三个仓库的 origin 都是 `https://github.com/vilicvane/anyremote.git`。Windows 旧预研与正式版历史相互独立；macOS 分支从正式版 `4f720fb` 分叉，保留原预研历史及同分支依赖快照。正式版按模块借鉴预研，不合并整条预研分支，也不通过跨仓库路径依赖构建。
- 当前 `main` 已建立可复用 crates workspace，范围和检查入口见 `docs/crates.md`。尚无完整产品客户端；不要把预研 Demo 描述为正式版已经实现的功能。

## 预研参考

- 先读 `docs/research-reference.md`，再按能力查阅 `research/docs/validation-status.md` 及相应源码、证据。
- 已验证代码基线为 `d6b2a40f8837f23efe0ba3009349e36bd5ba00d7`。后续目录说明提交不代表重新完成了功能验收。
- macOS 预研基线为 `4f720fb2dc8d51ef0de9e0cdd8617f9e7b424ed3`，范围和限制见 `research-macos/docs/mac-remote-*.md`。独立克隆内保留图形／视频 crates，构建不依赖正式仓库当前的未提交修改。
- `artifacts/` 保留在当前根目录，内有虚拟磁盘、实验配置、日志和凭据，不进入任何产品提交。预研文档中的历史 `artifacts/...` 链接在本机对应这里；不要批量改写历史证据。
- Windows 旧预研构建产物位于 `research/target/`。重新运行 Demo 前检查启动记录中的旧绝对路径，重新构建并生成本轮配置。不要直接重放旧提权脚本或复用过期的会话记录。

## 已确定的开发约束

- 初期目标是最新、完整功能的 Windows；以 Rust 实现基础能力。
- 采用双层授权：可独立复用的基础能力（`crates/` 下 11 个公共 crate 及 `demos/`）按公共 crate 标准开发，许可证保持 MIT；应用层（`apps/`、`crates/` 下的内部共享包 `anyremote-session`/`anyremote-audio-pipeline`/`anyremote-client-core`/`anyremote-host-core`/`anyremote-client-macos`/`anyremote-host-macos` 及 `tools/media-bench`）采用 `AGPL-3.0-only` + 商业双授权。公共 API 应有类型化参数、明确的资源/线程/取消语义、文档、独立示例及打包验证；不要引入预研目录构建依赖或把 Demo 线协议固定到基础库中。实际发布需另行授权。
- 客户端需保留在独立 APP 与完整桌面模式之间切换的设计空间，两者使用同一远端会话及 APP 实例；UAC 作为临时安全桌面视图，结束后回到原模式。底层共存已预研，客户端切换尚未实现，见 `research/docs/full-session-view.md`。
- 基础模块需要形成完整、健壮的实现，测试客户端界面可以简化。每个功能阶段都应提供用户可操作的验收入口。
- 以事件驱动和低延迟为目标，避免可以省去的计时器、批处理等待和无界队列。必要的协议超时、恢复期限应说明用途。
- 输入尽量保留原始信息，明确持键、失焦、断连和重连的状态语义。输入法继续利用客户端的原生候选界面。
- 传输先使用 QUIC，正式实现再建立必要的简单抽象；不要默认沿用 Demo 的每 APP 一连接或所有通道可靠有序的布局。
- 保留本机能力的使用空间，包括系统音频处理、Windows WebAuthn 和用户选择的 Passkey 提供器。
- 用户允许按进度提交代码。联调、验收和更新所用的测试环境是临时的。可按需关闭测试应用（包括 Terminal 及其标签）、清理测试会话、恢复或重启测试服务、客户端和虚拟机，直接继续工作。需要用户亲自点击 UAC、完成认证或反馈观察结果时再协调。
- `apps/desktop/src-tauri` 是独立的 Cargo workspace（不在根 `Cargo.toml` 的 `members` 中）；涉及 Rust 改动时需**同时**对根目录与 `apps/desktop/src-tauri` 执行 `cargo fmt --check`、`clippy --all-targets -- -D warnings` 及测试（`--manifest-path apps/desktop/src-tauri/Cargo.toml`），改动跨 crate 公共类型/事件后也需覆盖关联 crate 的 `--all-targets`（含集成测试，如 `anyremote-host-macos`）。
- 高复杂度不等于高不确定性。可行性已有证据的工作进入正式开发；出现可能否定技术路线的新问题时再做专项预研。
