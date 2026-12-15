# CrabHand

CrabHand は [Microsoft Freehand](https://github.com/microsoft/FreeHand) を独立して Rust で再実装したプロジェクトです。
ネイティブ実行ファイル `crabhand` で、ターミナルやローカルブラウザーからエージェントを利用できます。

[English](README.md) · [한국어](README.ko.md) · [简体中文](README.zh-CN.md) · **日本語** ·
[Français](README.fr.md) · [Español](README.es.md)

## インストールと実行

[Rust 不要の Linux・macOS・Windows 用バイナリ](rust/README.md#prebuilt-binaries) · [GitHub Releases][releases]

ソースからビルドする場合：

Linux または macOS で Rust 1.85 以降、C コンパイラー、Bash が必要です。

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

Cargo のバイナリディレクトリ（通常は `$HOME/.cargo/bin`）を `PATH` に追加し、`crabhand login` でログインしてから
作業対象のプロジェクトで `crabhand` を実行してください。ブラウザーを開くには `crabhand web` を実行します。シェルコマンドは
現在のユーザー権限で実行されるため、信頼できないプロジェクトにはコンテナーまたは仮想マシンを使用してください。

詳しくは [Rust ガイド](rust/README.md) と [デスクトップの設定](desktop/README.md#use-the-rust-backend) を参照してください。

## ライセンス

CrabHand は [MIT ライセンス](LICENSE)で配布され、Microsoft Corporation の元の著作権表示を含みます。
同梱されるコードと素材の表示は [第三者のライセンス情報](THIRD_PARTY_NOTICES.md)を参照してください。

[releases]: https://github.com/Sesame-Oil/CrabHand/releases
