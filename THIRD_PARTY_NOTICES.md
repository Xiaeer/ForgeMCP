# 第三方依赖

ForgeMCP 自有代码的许可证见 [LICENSE](LICENSE)。本仓库提交了 [Cargo.lock](Cargo.lock)，未将第三方 Rust 源码、Windows 系统组件、隧道客户端或便携 PowerShell 打包进源码树。

## Windows 桌面版

- Core 使用 [Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk/blob/main/LICENSE) 提供 MCP 协议支持，命令隔离使用 [Microsoft MXC SDK](https://github.com/microsoft/mxc/blob/main/LICENSE.md)。
- 远程适配器使用 Axum、Tokio 和 Rust 标准库提供本机 HTTP 服务。Core 通过 winreg 查询 Windows 安装记录。依赖版本见下表。
- 面板使用系统的 .NET Framework 和 WPF。配置云端连接时可另行获取 [OpenAI tunnel-client](https://github.com/openai/tunnel-client/releases/tag/v0.0.23) 和 [Microsoft PowerShell](https://github.com/PowerShell/PowerShell/releases/tag/v7.6.11)。它们由各自的发布者提供。
- 下面按 Cargo 包声明的许可表达式列出 Windows x64 解析结果，包含构建和测试依赖。仅凭此表无法确定某次链接实际包含的代码。分发二进制文件前，请核对具体构建中的依赖、Rust 标准库以及各组件随附的版权、许可和 NOTICE 文件。

## 核对依赖

在仓库根目录使用固定的 Rust 工具链。检查本地输出时请留意 Cargo 元数据会包含本机路径，公开报告只需要包名、版本和许可表达式。

```powershell
$graph = cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
$graph.packages |
    Where-Object { $_.source } |
    Sort-Object name, version |
    Select-Object name, version, license
```

## ForgeMCP 4.0.0 的 Windows 依赖

以下 273 个第三方包按包名和版本计数。可通过 [crates.io](https://crates.io/) 的相应版本查看源码和随包许可证。

<details>
<summary>MIT OR Apache-2.0 · 136</summary>

- `ahash 0.8.12`
- `allocator-api2 0.2.21`
- `anyhow 1.0.104`
- `base64 0.22.1`
- `base64 0.23.1`
- `bitflags 2.13.1`
- `block-buffer 0.10.4`
- `block-buffer 0.12.2`
- `bstr 1.13.0`
- `cc 1.4.2`
- `cfg-if 1.0.4`
- `chacha20 0.10.2`
- `chrono 0.4.45`
- `cpufeatures 0.2.17`
- `cpufeatures 0.3.1`
- `crc32fast 1.5.2`
- `crypto-common 0.1.7`
- `crypto-common 0.2.2`
- `digest 0.10.7`
- `digest 0.11.3`
- `displaydoc 0.2.7`
- `dyn-clone 1.0.20`
- `fdeflate 0.3.7`
- `find-msvc-tools 0.1.10`
- `flate2 1.1.10`
- `form_urlencoded 1.2.2`
- `fraction 0.15.4`
- `futures 0.3.33`
- `futures-channel 0.3.33`
- `futures-core 0.3.33`
- `futures-executor 0.3.33`
- `futures-io 0.3.33`
- `futures-macro 0.3.33`
- `futures-sink 0.3.33`
- `futures-task 0.3.33`
- `futures-util 0.3.33`
- `getrandom 0.2.17`
- `getrandom 0.3.4`
- `getrandom 0.4.3`
- `gif 0.14.2`
- `hashbrown 0.16.1`
- `hashbrown 0.17.1`
- `heck 0.5.0`
- `hex 0.4.3`
- `hmac 0.12.1`
- `http 1.5.0`
- `httparse 1.10.1`
- `httpdate 1.0.3`
- `hybrid-array 0.4.16`
- `idna 1.1.0`
- `image-webp 0.2.4`
- `ipnet 2.12.1`
- `itoa 1.0.18`
- `lazy_static 1.5.0`
- `libc 0.2.189`
- `lock_api 0.4.14`
- `log 0.4.33`
- `maybe-owned 0.3.4`
- `mime 0.3.17`
- `native-tls 0.2.18`
- `num 0.4.3`
- `num-bigint 0.4.8`
- `num-complex 0.4.6`
- `num-integer 0.1.47`
- `num-iter 0.1.46`
- `num-rational 0.4.2`
- `num-traits 0.2.19`
- `once_cell 1.21.4`
- `parking_lot 0.12.5`
- `parking_lot_core 0.9.12`
- `pastey 0.2.3`
- `percent-encoding 2.3.2`
- `png 0.18.1`
- `proc-macro2 1.0.107`
- `quinn 0.11.12`
- `quinn-proto 0.11.18`
- `quinn-udp 0.5.15`
- `quote 1.0.47`
- `rand 0.10.2`
- `rand_core 0.10.1`
- `rand_pcg 0.10.2`
- `ref-cast 1.0.26`
- `ref-cast-impl 1.0.26`
- `regex 1.13.1`
- `regex-automata 0.4.18`
- `regex-syntax 0.8.11`
- `regress 0.11.1`
- `reqwest 0.12.28`
- `rustc_version 0.4.1`
- `rustls-pki-types 1.15.1`
- `scopeguard 1.2.0`
- `semver 1.0.28`
- `serde 1.0.229`
- `serde_core 1.0.229`
- `serde_derive 1.0.229`
- `serde_derive_internals 0.30.0`
- `serde_json 1.0.151`
- `serde_path_to_error 0.1.20`
- `sha2 0.10.9`
- `sha2 0.11.3`
- `shlex 2.0.1`
- `smallvec 1.15.2`
- `socket2 0.6.5`
- `stable_deref_trait 1.2.1`
- `syn 2.0.119`
- `syn 3.0.3`
- `tempfile 3.27.0`
- `thiserror 2.0.20`
- `thiserror-impl 2.0.20`
- `tokio-rustls 0.26.5`
- `typenum 1.20.1`
- `ureq 3.6.0`
- `ureq-proto 0.7.2`
- `url 2.5.8`
- `utf8-zero 0.8.1`
- `weezl 0.1.12`
- `widestring 1.2.1`
- `windows 0.62.2`
- `windows_x86_64_msvc 0.52.6`
- `windows_x86_64_msvc 0.53.1`
- `windows-collections 0.3.2`
- `windows-core 0.62.2`
- `windows-future 0.3.2`
- `windows-implement 0.60.2`
- `windows-interface 0.59.3`
- `windows-link 0.2.1`
- `windows-numerics 0.3.1`
- `windows-registry 0.6.1`
- `windows-result 0.4.1`
- `windows-strings 0.5.1`
- `windows-sys 0.59.0`
- `windows-sys 0.60.2`
- `windows-sys 0.61.2`
- `windows-targets 0.52.6`
- `windows-targets 0.53.5`
- `windows-threading 0.2.1`

</details>

<details>
<summary>MIT · 55</summary>

- `axum 0.8.9`
- `axum-core 0.5.6`
- `bytes 1.12.1`
- `cfg_aliases 0.2.2`
- `cidr 0.3.2`
- `darling 0.24.0`
- `darling_core 0.24.0`
- `darling_macro 0.24.0`
- `data-encoding 2.11.1`
- `email_address 0.2.9`
- `fancy-regex 0.19.0`
- `fluent-uri 0.4.1`
- `generic-array 0.14.7`
- `http-body 1.1.0`
- `http-body-util 0.1.4`
- `hyper 1.11.0`
- `hyper-util 0.1.20`
- `jsonschema 0.49.9`
- `jsonschema-regex 0.49.9`
- `jsonschema-value 0.49.9`
- `memoffset 0.9.1`
- `micromap 0.3.0`
- `mio 1.2.2`
- `mxc-sdk 1.2.0`
- `nix 0.29.0`
- `outref 0.5.2`
- `referencing 0.49.9`
- `schannel 0.1.31`
- `schemars 1.2.2`
- `schemars_derive 1.2.2`
- `simd-adler32 0.3.10`
- `slab 0.4.12`
- `strsim 0.11.1`
- `strum 0.28.0`
- `strum_macros 0.28.0`
- `synstructure 0.13.2`
- `tokio 1.53.1`
- `tokio-macros 2.7.2`
- `tokio-util 0.7.19`
- `tower 0.5.3`
- `tower-http 0.6.11`
- `tower-layer 0.3.3`
- `tower-service 0.3.3`
- `tracelogging 1.2.4`
- `tracelogging_macros 1.2.3`
- `tracing 0.1.44`
- `tracing-attributes 0.1.31`
- `tracing-core 0.1.36`
- `try-lock 0.2.5`
- `uuid-simd 0.8.0`
- `vsimd 0.8.0`
- `want 0.3.1`
- `winreg 0.55.0`
- `winresource 0.1.34`
- `zmij 1.0.23`

</details>

<details>
<summary>Unicode-3.0 · 18</summary>

- `icu_collections 2.2.0`
- `icu_locale_core 2.2.0`
- `icu_normalizer 2.2.0`
- `icu_normalizer_data 2.2.0`
- `icu_properties 2.2.0`
- `icu_properties_data 2.2.0`
- `icu_provider 2.2.0`
- `litemap 0.8.2`
- `potential_utf 0.1.5`
- `tinystr 0.8.3`
- `writeable 0.6.3`
- `yoke 0.8.3`
- `yoke-derive 0.8.2`
- `zerofrom 0.1.8`
- `zerofrom-derive 0.1.7`
- `zerotrie 0.2.4`
- `zerovec 0.11.6`
- `zerovec-derive 0.11.3`

</details>

<details>
<summary>Apache-2.0 OR MIT · 16</summary>

- `atomic-waker 1.1.2`
- `autocfg 1.5.1`
- `base64ct 1.8.3`
- `bit-set 0.8.0`
- `bit-vec 0.8.0`
- `const-oid 0.10.3`
- `der 0.8.3`
- `equivalent 1.0.2`
- `fastrand 2.5.0`
- `idna_adapter 1.2.2`
- `pem-rfc7468 1.0.0`
- `pin-project-lite 0.2.17`
- `rustc-hash 2.1.3`
- `utf8_iter 1.0.4`
- `uuid 1.24.0`
- `zeroize 1.9.0`

</details>

<details>
<summary>Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT · 8</summary>

- `ambient-authority 0.0.2`
- `cap-fs-ext 4.0.2`
- `cap-primitives 4.0.2`
- `cap-std 4.0.2`
- `fs-set-times 0.20.3`
- `io-extras 0.19.0`
- `io-lifetimes 2.0.4`
- `io-lifetimes 3.0.1`

</details>

<details>
<summary>Apache-2.0 · 5</summary>

- `flatbuffers 25.12.19`
- `rmcp 3.1.2`
- `rmcp-macros 3.1.2`
- `sync_wrapper 1.0.2`
- `unicode-general-category 1.1.0`

</details>

<details>
<summary>MIT/Apache-2.0 · 5</summary>

- `ident_case 1.0.1`
- `num-cmp 0.1.0`
- `quick-error 2.0.1`
- `serde_urlencoded 0.7.1`
- `version_check 0.9.5`

</details>

<details>
<summary>Unlicense OR MIT · 5</summary>

- `aho-corasick 1.1.5`
- `byteorder-lite 0.1.0`
- `globset 0.4.20`
- `memchr 2.8.3`
- `winapi-util 0.1.11`

</details>

<details>
<summary>MIT OR Apache-2.0 OR Zlib · 3</summary>

- `lru-slab 0.1.3`
- `zune-core 0.5.3`
- `zune-jpeg 0.5.15`

</details>

<details>
<summary>Apache-2.0 OR ISC OR MIT · 2</summary>

- `hyper-rustls 0.27.9`
- `rustls 0.23.46`

</details>

<details>
<summary>CDLA-Permissive-2.0 · 2</summary>

- `webpki-root-certs 1.0.12`
- `webpki-roots 1.0.9`

</details>

<details>
<summary>ISC · 2</summary>

- `rustls-webpki 0.103.15`
- `untrusted 0.9.0`

</details>

<details>
<summary>MIT OR Zlib OR Apache-2.0 · 2</summary>

- `miniz_oxide 0.8.9`
- `miniz_oxide 0.9.1`

</details>

<details>
<summary>Zlib · 2</summary>

- `foldhash 0.2.0`
- `zlib-rs 0.6.8`

</details>

<details>
<summary>(MIT OR Apache-2.0) AND Unicode-3.0 · 1</summary>

- `unicode-ident 1.0.24`

</details>

<details>
<summary>0BSD OR MIT OR Apache-2.0 · 1</summary>

- `adler2 2.0.1`

</details>

<details>
<summary>Apache-2.0 AND ISC · 1</summary>

- `ring 0.17.14`

</details>

<details>
<summary>Apache-2.0 OR BSL-1.0 · 1</summary>

- `ryu 1.0.23`

</details>

<details>
<summary>Apache-2.0 WITH LLVM-exception · 1</summary>

- `winx 0.36.4`

</details>

<details>
<summary>Apache-2.0/MIT · 1</summary>

- `bytecount 0.6.9`

</details>

<details>
<summary>BSD-2-Clause OR Apache-2.0 OR MIT · 1</summary>

- `zerocopy 0.8.56`

</details>

<details>
<summary>BSD-3-Clause · 1</summary>

- `subtle 2.6.1`

</details>

<details>
<summary>MIT AND BSD-3-Clause · 1</summary>

- `matchit 0.8.4`

</details>

<details>
<summary>MIT-0 · 1</summary>

- `borrow-or-share 0.2.4`

</details>

<details>
<summary>Unlicense/MIT · 1</summary>

- `same-file 1.0.6`

</details>

<details>
<summary>Zlib OR Apache-2.0 OR MIT · 1</summary>

- `tinyvec 1.13.3`

</details>
