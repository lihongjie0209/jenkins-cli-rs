# 兼容性设计与验证

## 基线

官方源码已克隆到 `/root/code/jenkins-upstream`（开发环境），分析基线：
`jenkinsci/jenkins@89aca868df1fb91728706f530eec9399f981436e`。
项目本身不依赖这个路径；构建和执行也不依赖 Jenkins 源码。

关键参考：

- `cli/src/main/java/hudson/cli/CLI.java`：客户端生命周期、三种传输。
- `cli/src/main/java/hudson/cli/PlainCLIProtocol.java`：opcode、帧、流、退出码。
- `cli/src/main/java/hudson/cli/FullDuplexHttpStream.java`：双 POST、Session/Side、初始零字节。
- `cli/src/main/java/hudson/cli/SSHCLI.java`：SSH 端点发现和命令执行。
- `core/src/main/java/hudson/cli/CLICommand.java`：命令解析和服务端权限/退出码。

## 为什么不是每个版本一份客户端

2023 年以来的版本使用相同的 PlainCLIProtocol 操作码。
版本之间很多变化发生在**服务端命令实现、命令是否存在、插件选项及权限**，
不是客户端必须重写业务逻辑。把这些业务逻辑复制到 Rust 会更容易造成版本不一致。

因此适配分三层：

1. **版本策略**：`src/compat.rs` 解析 LTS、weekly 和 snapshot 版本；
   WebSocket 从 2.217 开始可用，已知更旧版本 auto 直接选择 HTTP；
   低于 2023 年目标基线 2.375.2 的版本在 info 标记为目标之外。
2. **传输能力**：auto 优先 WebSocket，仅当 Upgrade 握手以
   400/404/405/426/501 失败且**尚未发送命令**时改用 HTTP。
   401/403、TLS 错误和任何执行中断都不触发重放。
3. **命令能力**：`server commands` 实时请求服务端 `help`；
   具体帮助用 `help COMMAND`。核心/插件命令缺失、参数和权限错误，
   保留服务端 stderr 与退出码。不会因某个版本号看起来较新就声称插件能力存在。

客户端错误码也有真实代际差异：2.475 首次捕获 WebSocket 握手异常并返回 15，
此前发行版返回 -1（Unix 为 255）。这已成为版本策略和跨版本回归的一部分，
不是把所有版本强行当作最新 Java 客户端。

已确认的握手差异：2.375.3 没有 WebSocket Origin 校验，而 2.426.3 的
SECURITY-3315 修复加入了校验；较新版本还要求正确配置 Jenkins URL。
客户端统一发送从目标 HTTP(S) URL 派生、去掉 context path 的 Origin，
兼容旧版且不依赖对安全补丁回移范围的猜测。不会通过关闭服务端安全校验解决兼容问题。

目前没有人为编造的“2.375 实现/2.426 实现/2.580 实现”业务分支：
只有确有协议证据的差异才进入兼容策略。后续发现新的客户端协议差异时，
在该层加入策略并配套回归测试，而不是根据大致版本范围盲猜。

## 协议细节

- WebSocket：每条二进制消息为 `opcode + payload`。
- HTTP：大端 i32 长度（**不包含 opcode**）+ opcode + payload。
- 文本参数使用 Java `DataOutputStream.writeUTF` 的 **modified UTF-8**，
  包括 NUL 的双字节编码和补充平面字符的 UTF-16 代理对编码；
  不是直接发送标准 UTF-8。
- stdin/stdout/stderr 是二进制字节流，不按行缓存或强制转码。
- 完整校验所有 writeUTF 参数后才发送任何参数，避免后续参数编码失败而导致服务端
  在连接关闭时意外执行已经接收的部分命令。
- stdin 每帧最多 60,000 字节；有界通道处理背压。
- HTTP 使用独立 upload/download 请求和 UUID Session，发送 END_STDIN 后仍保持
  upload 可用于每 3 秒的 ENCODING 心跳，直到接收到 EXIT。
- 服务端 EXIT 为有符号 i32；按宿主操作系统的进程退出码规则转交。

## 已自动化覆盖

完整真实服务端结果（Linux，clean commit `2d5963eded87e5ab84354cb05d2ef98a4f2d7867`）：

| Jenkins LTS | WebSocket | HTTP duplex | auto | 真实 SSH | 场景检查 |
| --- | --- | --- | --- | --- | --- |
| 2.375.4 | 通过 | 通过 | 通过 | 通过 | 110 |
| 2.426.3 | 通过 | 通过 | 通过 | 通过 | 110 |
| 2.479.3 | 通过 | 通过 | 通过 | 通过 | 110 |
| 2.580.3 | 通过 | 通过 | 通过 | 通过 | 110 |

合计 **440 passed / 0 failed / 0 skipped**。正常和错误命令的 stdout、stderr、
退出码与对应版本官方 Java CLI 对比；新增 HTTP API 的 Golden 流程验证 Folder/Pipeline
创建维护、运行、日志/状态、结果物归档及下载内容的 SHA256。
这是代表版本验证，不是对整个版本区间或所有第三方插件逐版本穷举。
`docs/lts-results.json` 保留早期 57 场景的历史基线；完整报告由 Actions/Release 作为验证资产保存。

本地 Rust 测试覆盖：

- Profile 优先级、当前/默认/上一个 Profile、重命名、删除保护；
- 原子写入、Unix 0600、并发写入不丢更新、凭证引用不泄漏；
- 参数映射、原生命令透传、Java modified UTF-8；
- 正常和畸形帧、stdout/stderr 二进制分流、退出码；
- 执行前降级、认证错误不降级、START 后断线不重试；
- 执行超时和跨 origin 重定向拒绝。

真实服务端矩阵通过 `scripts/lts_matrix.py` 执行：

- 每个版本从其自身下载官方 `jenkins-cli.jar` 作为对照；
- Rust WebSocket、HTTP、auto 的命令结果；
- 正常、参数错误、对象不存在、未知命令的 stdout/stderr/退出码逐字节对比；
- 带上下文路径的 URL、API Token 认证和版本识别；
- 中文/emoji 名称、XML stdin、构建参数、同步构建和日志；
- Job 创建、查询、复制、禁用/启用、删除；
- Groovy stdin、二进制 stdout、超过 64KiB 的分帧输入和输出。

执行结果及镜像 digest 由脚本保存到 `docs/lts-results.json`；
未出现在结果文件中的版本只能称为**协议预期兼容**，不能称为已实测。

## 尚未作等价保证的组合

- SSH 使用系统 OpenSSH，而非内置 Java SSH 库；已在上述四版本的真实 SSH server 插件上
  验证身份、ACL、主机密钥拒绝、参数及二进制流。身份文件格式、agent、代理和交互仍遵循
  本机 OpenSSH；Windows 的信号/交互行为未作完整远程 E2E 保证。
- Bearer 认证是否有效由服务端认证插件决定；发送 Bearer 头不代表所有 Jenkins 都接受。
- 任意第三方插件的安装、升级、重启等有副作用命令未穷举测试；
  会正常传给服务端，但仍受插件版本和权限约束。
- WebSocket 和基础 URL 探测都只接受同 origin 重定向。
  跨 origin 迁移需要显式配置最终 URL，以防令牌转发。
- HTTP/WS 已统一支持 HTTP(S) 代理、WS CONNECT、NO_PROXY、
  企业 CA 和 PEM/PKCS#8 客户端 TLS 身份。
  SOCKS、Kerberos/NTLM 和硬件认证器专用配置仍未覆盖。
- 不支持 Java 客户端从 URL userinfo 提取认证；明确拒绝，避免凭证出现在 URL/日志。
- 不恢复已经被官方移除的 Remoting，也不处理旧 JVM 专用参数和 Java logger 级别。
- Shell completion 覆盖本地类型化命令；不缓存远端插件命令定义。
- Folder/Pipeline 便捷创建和状态/结果物查询是新增 HTTP API 能力，不假称为官方 CLI 原生命令；
  它们需要 HTTP 认证，并受服务端 Folder/Pipeline/归档插件能力与权限约束。

这些是明确的兼容边界，不以“1:1 已完成”掩盖未验证的行为。

二次审计及修复清单见 [parity-audit.md](parity-audit.md)。
