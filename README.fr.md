# CrabHand

CrabHand est une réimplémentation indépendante en Rust de [Microsoft Freehand](https://github.com/microsoft/FreeHand).
L’exécutable natif `crabhand` permet d’utiliser l’agent dans un terminal ou un navigateur local.

[English](README.md) · [한국어](README.ko.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
**Français** · [Español](README.es.md)

## Installer et démarrer

[Binaires sans Rust pour Linux, macOS et Windows](rust/README.md#prebuilt-binaries) · [GitHub Releases][releases]

Pour compiler depuis les sources :

Sous Linux ou macOS, il faut Rust 1.85 ou une version ultérieure, un compilateur C et Bash.

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

Ajoutez le répertoire des exécutables Cargo (généralement `$HOME/.cargo/bin`) à votre `PATH`, connectez-vous avec
`crabhand login`, puis lancez `crabhand` dans votre projet. La commande `crabhand web` ouvre le navigateur.
Les commandes du shell utilisent vos droits. Utilisez un conteneur ou une machine virtuelle pour les projets
auxquels vous ne faites pas confiance.

Voir le [guide Rust](rust/README.md) et la
[configuration de l’application de bureau](desktop/README.md#use-the-rust-backend).

## Licence

CrabHand est distribué sous [licence MIT](LICENSE) et conserve la mention de copyright originale
de Microsoft Corporation.
Les mentions relatives au code et aux ressources inclus figurent dans les [avis de tiers](THIRD_PARTY_NOTICES.md).

[releases]: https://github.com/Sesame-Oil/CrabHand/releases
