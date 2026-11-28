# ps-streaming

PS5 Remote Play 串流方案，面向不稳定网络：延迟不累积、断线不掉会话、支持补帧。

目前处于 M0 预研阶段，还不能用来玩。需求见 [docs/requirements.md](docs/requirements.md)，预研进展见 [docs/m0.md](docs/m0.md)。

## 结构

| 路径 | 内容 |
|---|---|
| `third_party/chiaki-ng` | chiaki-ng 子模块（PS5 协议库的 C 实现） |
| `crates/chiaki-sys` | 从子模块编译 chiaki-ng 协议库，并生成 FFI 绑定 |
| `crates/chiaki` | 安全的 Rust 封装 |
| `tools/probe` | M0 用的命令行探测工具 |

## 构建

需要 Rust 1.85+、C 编译器、libclang、pkg-config，以及 OpenSSL（libcrypto）和 libopus 的开发包。

```sh
git submodule update --init third_party/chiaki-ng
git -C third_party/chiaki-ng submodule update --init \
    third-party/nanopb third-party/jerasure third-party/gf-complete
cargo build
cargo test
```

## 用法

```sh
# 在局域网里找主机（默认对每个网卡的广播地址都发一遍）
cargo run -p probe -- discover
# 直接问某个地址
cargo run -p probe -- discover --host 192.168.1.23
```

日志级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug`。

## 许可证

AGPL-3.0-only，见 [LICENSE](LICENSE)。`third_party/chiaki-ng` 沿用其自身许可证（AGPL-3.0-only，附 OpenSSL 例外）。

本项目与 Sony Interactive Entertainment 无关。PlayStation 和 PS5 是其商标。
