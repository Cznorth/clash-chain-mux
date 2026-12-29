# Clash Chain Mux

把一堆 HTTP / SOCKS 代理批量映射成**各自独立的本地端口**。连某个本地端口，流量就按
「本机 Clash（第一跳）→ 目标代理（出口）→ 网站」走。

链路完全由软件自己实现，**不需要改 Clash 的任何配置**。

```
应用 ──▶ 127.0.0.1:20000 ──▶ Clash mixed 127.0.0.1:7890 ──▶ 代理 A ──▶ 网站
应用 ──▶ 127.0.0.1:20001 ──▶ Clash mixed 127.0.0.1:7890 ──▶ 代理 B ──▶ 网站
应用 ──▶ 127.0.0.1:20002 ──▶ Clash mixed 127.0.0.1:7890 ──▶ 代理 C ──▶ 网站
```

## 原理

每个本地端口是一个 **mixed 入站**：同时接受 HTTP 代理请求（含 `CONNECT`）和 SOCKS5，
所以浏览器的 HTTP/HTTPS 代理、`curl -x`、`socks5://` 都能直接用。

一条连接的处理顺序：

1. 本地端口接受客户端的 HTTP `CONNECT` 或 SOCKS5 请求，拿到目标 `host:port`；
2. 与**前置代理**（默认 `http 127.0.0.1:7890`，即 Clash 的 mixed 端口）建立 TCP，
   发 `CONNECT 目标代理地址` 让它开一条隧道；
3. 在隧道里与**目标代理**握手（SOCKS5 / SOCKS4 / HTTP CONNECT），下达「连到 host:port」；
4. 双向转发，统计流量。

前置代理关掉（或留空）时就是「直连目标代理」的普通用法。
`https://` 形式的上游代理当前版本没有实现，粘贴时会直接报错提示。

## 使用

1. 左侧粘贴代理，一行一个，点 **解析并生成端口**；
2. 确认顶部「前置代理」指向本机 Clash 的 mixed 端口（默认 `127.0.0.1:7890`，可点
   **用本机 Clash** 一键填好，**测试连通** 检查端口是否在听）；
3. 点 **启动**，右侧每个代理会得到一张卡片：本地端口、出口 IP、延迟、流量；
4. 需要验证出口时点 **全部检测**，或单行 **检测**（默认请求 `ip-api.com` 查出口 IP 与地区）；
5. 客户端里把代理设为 `127.0.0.1:对应端口` 即可。

启动时勾了「启动后自动检测」，会对每个端口自动跑一次出口检测。

### 支持的输入格式

```text
http://1.2.3.4:8080
socks5://user:pass@5.6.7.8:1080
1.2.3.4:1080                  # 用「默认协议」下拉框的协议
9.9.9.9:3128:user:pass        # 列表里常见的 host:port:user:pass
user:pass@10.0.0.5:1080
[2001:db8::1]:1080            # IPv6
socks4://1.2.3.4:1080
```

行尾的空格、`#` 注释、逗号分号等复制残留会被自动清掉；完全相同的代理自动去重。
解析失败的行会在输入框下面标出原因，不会影响其它行。

## 界面说明

| 区域 | 说明 |
| --- | --- |
| 前置代理 | 链式第一跳，一般是本机 Clash；支持 HTTP / SOCKS5 / SOCKS4，可带账号密码 |
| 默认协议 | 没写 `scheme://` 的行按此协议解析 |
| 起始端口 / 重新分配 | 新条目的本地端口从起始端口往上分配 |
| 局域网可访问 | 绑定 `0.0.0.0` 而不是 `127.0.0.1`（Windows 防火墙会询问一次） |
| 检测地址 | 出口检测用的 HTTP 接口，默认 `ip-api.com`，可换成别的返回 JSON 或纯文本 IP 的地址 |
| 备注 / 本地端口 | 映射卡片里可直接改，端口冲突会拒绝启动 |
| 流量 ↑/↓ (n) | 累计上行 / 下行字节，括号里是连接数 |

配置自动保存在 `%APPDATA%\clash-chain-mux\config.json`（点 **保存配置** 写入，
启动时自动读取），密码明文存储在该文件里，注意保管。

## 构建

```bat
cargo build --release
:: 产物：target\release\clash-chain-mux.exe（单文件，无需安装）
```

或双击 `build.bat`，会编译并顺手把 exe 复制到 `dist\`。

要求：Rust stable（`x86_64-pc-windows-msvc`）。首次编译需要联网拉依赖。

## 测试

```bat
cargo test
:: 真实链路验证（需要本机 127.0.0.1:7890 的 Clash mixed 正在运行）
cargo test live_ -- --ignored --nocapture --test-threads=1
```

内置测试会起一个假的 HTTP CONNECT 前置、一个假 SOCKS5 出口和一个假目标站，
验证 `本地端口 → 前置 → 出口 → 目标` 这条链以及 HTTP / SOCKS5 两种入站都能通。

## 已知限制

- 只代理 TCP；不做 UDP（SOCKS5 的 UDP ASSOCIATE 会返回「不支持」）。
- HTTP 入站按 `Connection: close` 转发普通请求，一条连接请求一次；`CONNECT` 隧道是全双工的。
- `https://` 上游代理未实现（代理本身的 TLS 需要额外的证书策略）。
- 不支持在软件内切换 Clash 的节点/策略组——那是 Clash 的事，本软件只负责把每个代理
  绑到固定本地端口。

## 许可

本项目采用 [MIT + No Capture License (MITNC-1.1)](LICENSE)。

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE)

`NC` 指 **No Capture**，不是非商业许可。对非 Excluded Party 而言，商业使用、fork 和转售仍然允许。
该许可属于源码可用许可，并非 OSI 开源许可。
