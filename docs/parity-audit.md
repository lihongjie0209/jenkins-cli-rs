# 与官方 Jenkins CLI 的二次功能审计

基线：`jenkinsci/jenkins@89aca868df1fb91728706f530eec9399f981436e`。
这里比较的是功能、字节流和脚本可依赖的行为，不要求复刻 Java/args4j 参数拼写。
真实版本执行结果以 E2E 报告为准；下表“已修复”指实现和对应本地回归测试存在，
不等于所有操作系统、代理产品和第三方认证插件都已穷举验证。

## 本轮确认并修复的差距

| 项目 | 原差距 | 修复 |
| --- | --- | --- |
| 显式认证优先级 | Clap 把环境变量作为显式参数，`--auth` 与残留用户/令牌环境变量冲突 | 认证环境变量在连接解析阶段读取，显式 `--auth`/`--bearer` 优先；不完整环境认证仍报错，不会悄悄匿名连接 |
| 本地 Profile 管理 | 不完整远程认证环境变量会阻止本地命令解析 | 本地 Profile/completion 操作不读取远程凭据 |
| Profile 参数位置 | 只能在命令名前选择 Profile | `--profile`/`--config` 支持本地类型化子命令后的全局参数；原生命令和 `run --` 参数仍不拦截 |
| 旧环境变量 | 缺少官方 `HUDSON_URL` 回退 | 保留 `JENKINS_URL` 与 Profile 优先级后支持 `HUDSON_URL` |
| 受限 UI | 强制 `/login` 暴露 Jenkins 版本，否则无法调用实际可用的 CLI | auto 接受无版本元数据；显式 WebSocket 不访问 UI/login；`server info`/SSH 仍验证服务端身份 |
| WebSocket 重定向 | 官方允许握手重定向，Rust 直接失败 | 执行前跟随有界的同 origin 重定向，保持正确 Origin；跨 origin 拒绝并且不发送命令 |
| 握手/断线退出码 | 所有本地错误都为 1 | 按发行版客户端匹配：2.475 起 WebSocket 握手失败为 15，更早为 255；非 Jenkins HTTP duplex 为 3；传输断线/异常为 255；远程 EXIT 不改写 |
| HTTP 上传完成 | 上传响应先完成可能把仍在途的 EXIT 误报为失败 | 上传成功不等于命令完成，继续读取下载直到 EXIT/失败 |
| HTTP/WS 代理不一致 | HTTP 可能使用环境代理，WebSocket 始终直连 | 共享代理选择；支持 `--proxy`、`--no-proxy`、HTTP(S)/ALL_PROXY、NO_PROXY；WS 使用 HTTP CONNECT，支持代理 Basic 认证及 HTTPS 代理 |
| TLS 配置 | 仅支持根 CA，无法连接要求客户端证书的入口 | HTTP/WS 共享 PEM CA 和客户端证书链/PKCS#8 key 设置；默认校验 TLS，不把 Jenkins Authorization 放进代理 CONNECT |
| 管道错误 | 网络 BrokenPipe 也可能被当成 `... \| head` 正常退出 | 只有明确的 stdout/stderr BrokenPipe 返回 0，网络写失败返回非零 |
| 双向流公平性 | 持续 stdout 优先可能饿死 stdin | 输入、输出和心跳公平调度，有界队列防止无限堆积 |
| SSH 选定身份 | 指定 `-i` 后仍可能尝试不相关 agent/default keys | 显式键启用 `IdentitiesOnly=yes`，检查文件存在，no-key-auth 与显式 `-i` 互斥 |
| SSH 信任隔离 | 只能使用用户默认 SSH 配置/known_hosts | 新增可持久化 `--known-hosts` 和 `--ssh-config`；指定 known_hosts 后不回退系统全局信任 |
| 常用命令参数 | 缺少 node reconnect 的官方 `-f` | `node connect --force` |
| Job 参数定义 | enable/disable 错误声明为多 Job 参数 | 对齐官方单 Job 定义，本地拒绝多余参数；新增 `job reload` |
| View 操作 | 必须记忆原生命令名称 | 新增类型化 view get/create/update/delete/add-jobs/remove-jobs |
| 全流程配置 | Folder/Pipeline 创建必须自行拼 XML，缺少结构化构建状态 | 新增 folder create --parents、pipeline create/update --file、build status --json |
| 配置更新编码 | Jenkins 的 config.xml 更新接口未声明 charset 时可能按 Latin-1 解码，破坏中文字段 | 所有 XML POST 显式 application/xml; charset=UTF-8，保留已有 Pipeline 非 definition 配置 |
| 结果物 | 官方原生命令没有通用归档下载入口 | 新增 artifact list/download，固定构建号、路径校验、流式原子写入和 SHA256 |

关键官方实现：

- `CLI.java`：环境认证优先级、URL 回退、WebSocket 重定向及握手错误码 15。
- `FullDuplexHttpStream.java`：UI 探测是 best-effort，HTTP 上传/下载独立。
- `PlainCLIProtocol.java`：modified UTF-8、opcode、独立 stdout/stderr、i32 EXIT。
- `SSHCLI.java` / `PrivateKeyProvider.java`：显式身份与默认身份选择。
- `ConnectNodeCommand.java`：`-f`。
- `ParameterizedJobMixIn.java` 中 `@CLIMethod`：enable/disable 为单 Job。
- `*ViewCommand.java`：View XML stdin 和成员关系参数顺序。

真实对照发现旧版握手异常未捕获，因此必须区分客户端发行代际。
已比对官方 [2.474 CLI.java](https://github.com/jenkinsci/jenkins/blob/jenkins-2.474/cli/src/main/java/hudson/cli/CLI.java)
与 [2.475 CLI.java](https://github.com/jenkinsci/jenkins/blob/jenkins-2.475/cli/src/main/java/hudson/cli/CLI.java)，
后者首次加入 `DeploymentHandshakeException` → 15 的处理。
无效 Basic 凭据可能在版本头被附加前即遭拒绝；仅在握手失败且版本未知时，
客户端对同 origin `/login` 做一次有界、无 Authorization 的元数据查询，绝不重放命令。
参考 Java 客户端偶发的 Tyrus NPE 是测试基础设施异常，不通过放宽退出码集合来掩盖。

本地回归主要在 `tests/transport_safety.rs`、`tests/profiles.rs`、
`src/cli.rs` 与 `src/proxy.rs` 的测试模块中。真实 E2E 独立运行，
不会用 mock 的通过数代替真实版本的通过数。

## 有意保留的差异

- 不重新启用官方移除的 Java Remoting 或 JVM 专属参数。
- URL 中不允许 Jenkins userinfo 凭据；用 `--auth @file` 或 Profile 引用代替。
- 不跨 origin 自动转发 Jenkins 凭据；跨 origin 迁移应显式配置最终 URL。
- SSH 默认接受新主机但拒绝已变更密钥；比历史 Java 客户端默认信任策略更保守。
- 本地用法/配置错误采用 Rust CLI 的错误报告，不复刻 Java 异常栈。
- 不支持 SOCKS、Kerberos/NTLM 协商和 PKCS#11/硬件证书专用配置。
- TLS key 当前使用未加密 PKCS#8 PEM；SSH 的加密私钥/agent 按本机 OpenSSH 行为处理。
- 客户端对单个协议帧有 16 MiB 上限；这是内存保护，不是任意大小单帧兼容承诺。
  按官方客户端方式分帧的连续大流不受总大小限制。
- 不声称“任意插件所有版本均测试过”。命令和权限由服务端执行，缺失功能返回服务端错误；
  测试框架必须对未执行能力标明 skipped，而不是按协议支持推定 passed。
