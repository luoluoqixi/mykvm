# MyKVM GPUI

进入仓库的 `gpui/` 目录，用 Rust 工具链构建和运行。

```
cd gpui
cargo build
cargo run
```

Windows 使用 MSVC 和 Windows SDK。macOS 使用 Xcode Command Line Tools 及 nightly Rust，运行键鼠共享需要系统辅助功能授权。Linux 的键鼠能力取决于 MyKVM 上游运行时，当前版本主要面向 Windows 和 macOS。

运行 `cargo run -- --preview` 可检查窗口大小和界面缩放。预览使用临时配置，禁用共享和配对，不会占用已有 MyKVM 的单实例锁。正常启动沿用原版的 `layout.json` 和单实例锁，两版可以轮流使用。`cargo run -- --no-start` 可在正常启动时保持共享停止。关闭主窗口会保留 Windows 或 macOS 托盘，从托盘菜单可以退出。

## Windows MSI

安装 .NET SDK，并在 `gpui/` 目录运行：

```powershell
cargo install cargo-bundle --version 0.12.0 --locked
cargo bundle --release --format wxsmsi
```

安装包位于 `target/release/bundle/wxsmsi/bin/Release/mykvm-gpui.msi`。默认安装到 `Program Files`。

需要锁屏控制时，在受控端打开「设置 → 本机信息」并安装锁屏输入服务。服务登记当前已安装的 `mykvm-gpui.exe`，安装需要管理员权限，且程序必须位于 `Program Files` 的受保护目录中。已有旧版服务可点击「修复」切换到当前 EXE。升级或卸载 MSI 前，先在设置里卸载锁屏输入服务；升级后可重新启用。

## macOS

`cargo build --release` 仅生成 Unix 可执行文件。
使用 `cargo bundle --release` 生成 .app

```sh
cargo install cargo-bundle --version 0.12.0 --locked
cargo bundle --release
open "target/release/bundle/dmg/MyKVM GPUI.dmg"
```

## 同步上游

构建脚本以语法树读取 `../src-tauri/src/lib.rs`，在 Cargo 输出目录生成去掉 Tauri 窗口和插件的入口。输入捕获、注入、局域网发现、QUIC、剪贴板、文件传输和配对直接编译上游 Rust 模块。适配集中在 `build.rs` 和 `src/desktop.rs`。合并上游后，在 `gpui/` 中执行 `cargo test`。如果上游修改了桌面生命周期或拖放回调，再对应调整构建适配。

设置中可以调整端口、主题、语言、全局快捷键和修饰键映射，也可以查看本机连接状态、实时性能与诊断。Windows 和 macOS 的「登录时启动」单独登记 GPUI 可执行文件；移动可执行文件后需要重新启用登录项。

底栏显示 GPUI 包版本。GPUI 不随上游 Tauri 发行版更新。
