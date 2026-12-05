# network-services Specification

## Purpose

定义 DevKit-Rust 的 TFTP 服务、TCP/UDP 网络调试与多串口 TCP 桥接等独立网络服务的行为契约，涵盖协议兼容、并发隔离、远程管理与设备插件接入。

## Requirements

### Requirement: TFTP 并发文件传输服务

TFTP 工具 MUST 支持配置监听地址、端口与服务根目录，实现 RFC 1350 读写请求（RRQ/WRQ）、二进制传输模式及 `blksize`/`timeout`/`tsize` 选项协商，并支持多客户端并发独立传输且限制文件访问不越出所选根目录。

#### Scenario: 多设备并发拉取与上传固件

- **WHEN** 两个嵌入式设备同时向运行中的 TFTP 服务发起读写请求，其中一路发生超时失败
- **THEN** 另一路传输独立完成不受中断，所有请求路径均严格限制在配置的根目录内并记录传输日志。

### Requirement: TCP/UDP 网络调试与插件接入

网络助手 MUST 支持 TCP Server、TCP Client 与 UDP 模式的双向数据收发、ASCII/HEX 查看、连接状态与本地日志记录。网络调试服务 MUST 实现 `net` 传输类型的流会话桥接并在工具栏提供设备插件入口，会话停止时 MUST 自动解绑并释放插件租约。

#### Scenario: TCP/UDP 报文收发与插件绑定

- **WHEN** 用户建立 TCP 或 UDP 调试会话并绑定声明支持 `net` 的设备插件，随后停止网络会话
- **THEN** 会话运行期间可同时查看收发日志并允许插件通过受控流接口通信，会话停止后插件自动停止且无法继续发送。

### Requirement: 多串口到 TCP 双向桥接与冲突保护

串口 TCP 桥接器 MUST 支持最多 8 路独立的串口与 TCP 端口双向透传通道，并对串口与 TCP 监听端口实施冲突检测，拒绝同一端口被多路同时占用。桥接器 MUST 记录通道连接、透传状态与错误事件。

#### Scenario: 启用多路桥接并拦截端口冲突

- **WHEN** 用户启用第一路串口桥接后，尝试在第二路配置相同的串口或 TCP 监听端口
- **THEN** 第一路正常为 TCP 客户端提供串口透传，第二路因端口冲突被拒绝启动并明确提示原因。

### Requirement: 桥接 Telnet 兼容与 JSON 行远程管理

桥接 TCP 输入 MUST 正确解析受支持的 Telnet IAC 协商与转义序列，避免将协议控制字节直接透传至串口。桥接器 MUST 支持基于 JSON 行协议的远程管理接口，用于查询通道列表、广播状态变化以及在身份隔离范围内执行通道启停。

#### Scenario: Telnet 客户端接入与远程通道控制

- **WHEN** Telnet 客户端向桥接通道发送 IAC 协商序列，同时管理客户端通过 JSON 行协议查询并启停通道
- **THEN** Telnet 协商字节按配置处理且仅真实负载进入串口，管理客户端获得准确通道状态并按权限控制启停。
