# CrabHand

CrabHand es una reimplementación independiente en Rust de [Microsoft Freehand](https://github.com/microsoft/FreeHand).
El ejecutable nativo `crabhand` permite usar el agente desde una terminal o un navegador local.

[English](README.md) · [한국어](README.ko.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · **Español**

## Instalación y uso

[Binarios sin Rust para Linux, macOS y Windows](rust/README.md#prebuilt-binaries) · [GitHub Releases][releases]

Para compilar desde el código fuente:

En Linux o macOS, necesitas Rust 1.85 o posterior, un compilador de C y Bash.

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

Añade a `PATH` el directorio de ejecutables de Cargo (normalmente `$HOME/.cargo/bin`), inicia sesión con
`crabhand login` y ejecuta `crabhand` desde tu proyecto. El comando `crabhand web` abre el navegador.
Los comandos del shell se ejecutan con tus permisos. Usa un contenedor o una máquina virtual para proyectos en
los que no confíes.

Consulta la [guía de Rust](rust/README.md) y la
[configuración de la aplicación de escritorio](desktop/README.md#use-the-rust-backend).

## Licencia

CrabHand se distribuye bajo la [licencia MIT](LICENSE) y conserva el aviso de copyright original de
Microsoft Corporation. Consulta los [avisos de terceros](THIRD_PARTY_NOTICES.md) del código y los recursos incluidos.

[releases]: https://github.com/Sesame-Oil/CrabHand/releases
