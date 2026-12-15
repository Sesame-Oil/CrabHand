# CrabHand

CrabHand 是 [Microsoft Freehand](https://github.com/microsoft/FreeHand) 的独立 Rust 重实现。它提供终端和本地浏览器中的
智能体运行环境，可通过原生程序 `crabhand` 启动。

[English](README.md) · [한국어](README.ko.md) · **简体中文** · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

## 安装和运行

[Linux、macOS 和 Windows 预编译程序（无需 Rust）](rust/README.md#prebuilt-binaries) · [GitHub Releases][releases]

从源码构建：

在 Linux 或 macOS 上安装 Rust 1.85 或更新版本、C 编译器和 Bash。

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

确保 Cargo 的程序目录（默认为 `$HOME/.cargo/bin`）已加入 `PATH`，运行 `crabhand login` 登录，然后在项目目录中运行
`crabhand`。
运行 `crabhand web` 可打开本地浏览器界面。Shell 命令以当前用户权限运行，请在容器或虚拟机中处理不信任的项目。

更多信息见 [Rust 指南](rust/README.md)。从源码构建 Electron 应用需要 Node 22.12 或更新版本，
请参阅 [Rust 桌面端设置](desktop/README.md#use-the-rust-backend)。

## 许可证

CrabHand 采用 [MIT 许可证](LICENSE)，并保留 Microsoft Corporation 的原始版权声明。附带代码和资源的声明见
[第三方声明](THIRD_PARTY_NOTICES.md)。

[releases]: https://github.com/Sesame-Oil/CrabHand/releases
