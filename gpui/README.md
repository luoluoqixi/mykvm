# MyKVM GPUI

进入仓库的 `gpui/` 目录，用 Rust 工具链构建和运行。

```
cd gpui
cargo build
cargo run
```

Windows 使用 MSVC 和 Windows SDK。macOS 使用 Xcode Command Line Tools 及 nightly Rust，运行键鼠共享需要系统辅助功能授权。Linux 的键鼠能力取决于 MyKVM 上游运行时，当前版本主要面向 Windows 和 macOS。

运行 `cargo run -- --preview` 可检查窗口大小和界面缩放。预览使用临时配置，禁用共享和配对，不会占用已有 MyKVM 的单实例锁。正常启动沿用原版的 `layout.json` 和单实例锁，两版可以轮流使用。`cargo run -- --no-start` 可在正常启动时保持共享停止。关闭主窗口会保留 Windows 或 macOS 托盘，从托盘菜单可以退出。

## 鼠标发送频率

在控制端的「设置 → 共享 → 鼠标发送频率上限」选择 125 Hz（默认）、250 Hz、500 Hz 或 1000 Hz。选择后自动保存，移动和拖动立即使用新上限，无需重启共享或升级受控端。实际发送频率受鼠标回报率、移动速度和系统调度影响。高频档位会增加 CPU 和网络开销。

鼠标留在本机时，普通移动不会发往远端。在远端停稳后，最后一个待发位置发送完就停止发送普通移动。按住键或鼠标按钮时，仍会按需每 250 毫秒同步一次按住状态。切屏、点击、滚动和退回本机时保留必要的定位和停放消息。

在「设置 → 性能监控」打开实时采样。持续匀速移动时，控制端可查看坐标入队速率和最大间隔，受控端可查看合并、接收和派发情况。间隔包含主动停顿，派发耗时只计算本机调用。升级 Mac 受控端后，已排队的同屏连续普通移动可合并到较新的位置，拖动、按键状态同步和停放消息保留顺序。

## 键鼠状态

主窗口底栏显示当前键鼠去向和接收就绪状态。仅当控制端开启共享且主窗口可见时，界面才每秒读取一次键鼠状态。最小化或隐藏会暂停界面刷新，重新显示时立即更新。受控端不轮询键鼠状态，Mac 在打开面板或进入接收模式时检查接收条件。

Windows 控制端随共享启动键盘监测，在本机就能验证回调。隐藏窗口不影响后台故障检测与恢复。启动后第一次真实按键前显示「等待按键验证」，仍可以正常跨屏。检测到回调缺失时会释放远端按住的输入，键鼠一起退回本机。此时在本机轻按并松开 Shift，待回调验证通过再跨屏。已落到本机的按键不会重放。底栏的恢复次数按本次捕获会话累计。

键盘钩子状态反映 Windows 本机回调。远端链路状态反映当前受控端的键盘流确认情况，包含心跳确认。Mac 端若开启安全键盘输入，底栏会单独显示键盘不可用。

## 键盘传输

GPUI 两端之间的键盘按下、松开和重复按键使用独立的 QUIC 可靠有序流。底层仍通过 UDP 承载，QUIC 流负责重传和保持顺序。鼠标继续使用 QUIC 数据报，剪贴板和文件使用各自的流。原生输入回调只向有界队列提交按键，不等待网络确认。

键盘流具有心跳和接收确认。持续约 3 秒无法传输或收到确认时会关闭连接、丢弃未完成的按键队列，并释放受控端记录的按键，重连后不重放旧按键。可靠传输保证连接正常期间的有序交付，接收确认不代表目标应用已处理输入。

Windows 和 macOS 都需要更新到此 GPUI 版本才能使用可靠键盘传输。旧版明确拒绝键盘流能力探测时，会兼容使用原来的键盘数据报，并在日志中提示；探测超时会报告连接故障。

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

构建脚本以语法树读取 `../src-tauri/src/lib.rs`，在 Cargo 输出目录生成去掉 Tauri 窗口和插件的入口。输入捕获、注入、局域网发现、剪贴板、文件传输和配对复用上游 Rust 模块。桌面适配集中在 `build.rs` 和 `src/desktop.rs`，键盘可靠传输适配位于 `build/keyboard.rs`、`src/keyboard_transport.rs` 和 `src/keyboard_input.rs`。这些适配在 Cargo 输出目录生成输入和 QUIC 模块，保持 `src-tauri/` 原文件不变。合并上游后，在 `gpui/` 中执行 `cargo test`；如果上游改变了适配位置，构建会提示需要调整对应的适配。

设置中可以调整端口、主题、语言、全局快捷键和修饰键映射，也可以查看本机连接状态、实时性能与诊断。Windows 和 macOS 的「登录时启动」单独登记 GPUI 可执行文件；移动可执行文件后需要重新启用登录项。

底栏显示 GPUI 包版本。GPUI 不随上游 Tauri 发行版更新。
