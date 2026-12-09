# Jenkins CLI（Rust）

> 发布状态以 [GitHub Releases](https://github.com/lihongjie0209/jenkins-cli-rs/releases) 为准。
> 正式版本只有在完整官方 CLI 对照矩阵通过发布门禁后才创建；源码可安装不等于验证已完成。

不依赖 Java 的 Jenkins CLI，支持多 Profile、官方原生命令和插件命令。

原生命令层不是 REST API 的不完整替代：直接实现 Jenkins **PlainCLIProtocol**，把命令、参数、
stdin 发给服务端，保留 stdout、stderr 和服务端退出码。业务逻辑和权限检查由
Jenkins 本身执行，因此不需要为每个插件编写客户端适配器。
目录/Pipeline 的便捷配置、结构化构建状态和结果物下载是额外的 HTTP API 能力，
复用同一套 Profile、认证、TLS 和代理设置。

## 安装

```sh
cargo install --path . --locked
jenkins --help
```

Rust 2024 edition；Linux 编译需要 OpenSSL 开发包和 pkg-config
（Debian/Ubuntu：`apt install libssl-dev pkg-config`）。
WebSocket/HTTP 运行时不需要 Java；SSH 模式另外需要系统 OpenSSH 客户端。

## Profile

```sh
# 推荐保存令牌的环境变量名，而不是令牌内容
export DEV_JENKINS_TOKEN='...'
jenkins profile add dev \
  --url https://jenkins.example.com/jenkins \
  --user alice --token-env DEV_JENKINS_TOKEN \
  --activate --default

jenkins profile add prod \
  --url https://jenkins-prod.example.com \
  --auth-file /secure/prod-jenkins-auth
# 文件内容：alice:API_TOKEN

jenkins profile list
jenkins profile use prod
jenkins profile use -                 # 返回上一个 Profile
jenkins profile current
jenkins profile set-default dev
jenkins profile unset-current         # 清除当前覆盖，使用默认 Profile

jenkins --profile dev job list        # 仅这次调用使用 dev，不修改配置
JENKINS_PROFILE=prod jenkins who-am-i

jenkins profile show prod             # 只显示引用，不读取/显示令牌值
jenkins profile rename prod production
jenkins profile remove production --force
jenkins profile path
```

Profile 优先级：`--profile/-P` > `JENKINS_PROFILE` > current > default。
当前和默认都未设置时，不会擅自选择唯一 Profile。
显式指定不存在的 Profile 会报错，不会悄悄落到另一个环境。

配置文件使用平台标准配置目录：

- Linux：`$XDG_CONFIG_HOME/jenkins-cli/config.toml`，通常是 `~/.config/jenkins-cli/config.toml`
- macOS：`~/Library/Application Support/jenkins-cli/config.toml`
- Windows：`%APPDATA%\jenkins-cli\config\config.toml`

可用 `--config PATH` 或 `JENKINS_CLI_CONFIG` 覆盖。
写入采用文件锁和同目录原子替换；Unix 配置文件权限为 `0600`。
密钥文件引用在创建 Profile 时转为绝对路径。
`profile set` **完整替换**已有定义，不是字段合并。

## 使用

连接参数放在子命令**之前**，以免与插件的同名参数冲突。
`--profile` / `--config` 也可放在本地类型化子命令之后，例如
`jenkins job list --profile dev`；原生命令及 `run --` 之后的参数仍原样透传。

### 从目录到结果物的完整流程

这里的“目录”指 Jenkins 的 **Folder 任务容器**，不是任意远端文件系统目录。
Folder 需要 `cloudbees-folder` 插件；Pipeline 需要 `workflow-job`、
`workflow-cps` 及 Jenkinsfile 所用步骤的插件。服务端未安装时会明确报错，不会假造成功。

```sh
# 1. 建目录，支持嵌套、幂等创建
jenkins -P dev folder create team/backend --parents

# 2. 从本地 Jenkinsfile 创建默认开启 sandbox 的 Pipeline
jenkins -P dev pipeline create team/backend/demo \
  --file ./Jenkinsfile --description 'CLI managed demo'

# 3. 维护：仅更换 inline definition，保留 description/properties/triggers/disabled
jenkins -P dev pipeline update team/backend/demo --file ./Jenkinsfile
jenkins -P dev pipeline get team/backend/demo > pipeline-config.xml

# 4. 执行并等待结果；返回 Jenkins 构建结果退出码
jenkins -P dev build run team/backend/demo --wait --console

# 5. 查询结果、查看日志；生产并发场景请使用实际构建号，而不是 lastBuild
jenkins -P dev build status team/backend/demo lastBuild --json
jenkins -P dev build log team/backend/demo lastBuild --tail 100
jenkins -P dev build log team/backend/demo 1 --follow

# 6. 枚举和下载归档结果物
jenkins -P dev artifact list team/backend/demo 1 --json
jenkins -P dev artifact download team/backend/demo 1 --output ./downloads --json
jenkins -P dev artifact download team/backend/demo 1 \
  --path result.txt --output ./selected
jenkins -P dev artifact download team/backend/demo lastSuccessfulBuild \
  --include '**/*.zip' --output ./packages
```

一个最小的 Scripted Jenkinsfile（需要 Pipeline basic steps）：

```groovy
node {
    writeFile file: 'result.txt', text: 'hello from Jenkins\\n'
    archiveArtifacts artifacts: 'result.txt', fingerprint: true
}
```

- 结果物必须先由 Jenkinsfile `archiveArtifacts` 归档；未归档的工作区文件不是结果物。
- 别名仅解析一次，下载始终固定到同一真实构建号，防止并发构建混包。
- 下载保留相对目录、流式传输、返回 SHA256；文件完整写入后才原子落盘。
  默认拒绝覆盖，显式 `--overwrite` 才替换已有普通文件。
- 拒绝路径穿越、绝对路径、目录 symlink、Windows 设备名/ADS 和大小写冲突路径；
  请使用自己控制的输出目录，不要让其他本地用户并发修改下载目录结构。
- 不会自动解压归档；跨 origin 的外部 Artifact Manager 重定向目前拒绝，
  避免把 Jenkins 凭据发给外部存储。标准 Jenkins 归档下载不受此限制。
- `pipeline update --file` 不会静默覆盖 SCM/multibranch definition；
  此类配置请使用 `job get/update` 的显式 XML 路径。
- 这些新增 API 命令需要 HTTP 认证；若 Profile 使用 SSH，请为它们指定
  `--transport auto` 并配置 HTTP API Token。原生命令仍可以走 SSH。

```sh
jenkins -P dev server info --json      # 服务端版本、兼容策略、SSH 端点
jenkins -P dev server commands         # 服务端实时命令列表，包括插件命令
jenkins -P dev help build              # 服务端命令帮助

jenkins -P dev job list
jenkins -P dev job get my-job > job.xml
jenkins -P dev job create new-job < job.xml
jenkins -P dev job update my-job < job.xml
jenkins -P dev job copy my-job new-copy
jenkins -P dev job disable my-job
jenkins -P dev job enable my-job
jenkins -P dev job delete new-copy
jenkins -P dev job reload my-job

jenkins -P dev build run my-job --wait --console --param BRANCH=main
jenkins -P dev build run my-job --follow --console
jenkins -P dev build log my-job lastBuild --follow --tail 100
jenkins -P dev build delete my-job 1-10
jenkins -P dev build stop my-job        # 停止该 Job 的所有运行中构建；需服务端支持

jenkins -P dev node offline agent-1 --message 'maintenance'
jenkins -P dev node online agent-1
jenkins -P dev node connect agent-1 --force
jenkins -P dev plugin list
jenkins -P dev plugin install git --deploy
jenkins -P dev view create team-view < view.xml
jenkins -P dev view add-jobs team-view my-job
jenkins -P dev view get team-view
```

所有服务端原生命令都能透传，包括尚未提供类型化包装的命令：

```sh
jenkins -P dev who-am-i
jenkins -P dev list-jobs
jenkins -P dev groovy = < script.groovy
jenkins -P dev install-plugin = < plugin.hpi

# run -- 消除本地子命令命名冲突，后续参数原样发送
jenkins -P dev run -- build my-job -s -v -p BRANCH=main
jenkins -P dev run -- help
jenkins -P dev run -- some-plugin-command --plugin-option value
```

`build --wait` 对应 Jenkins `build -s`；`--follow` 对应 `-f`；
`--wait-started` 对应 `-w`。`--console` 对应 `-v`，应配合 wait/follow。
不自动把 `@file` 展开成命令参数；命令所需的文件通过 stdin 传输，
避免把服务端文件引用和客户端文件引用混淆。

## 认证与网络

```sh
# 不持久化的连接覆盖
jenkins --url https://ci.example --auth @/secure/auth who-am-i
JENKINS_USER_ID=alice JENKINS_API_TOKEN='...' jenkins -P dev who-am-i
jenkins -P dev --bearer @/secure/bearer who-am-i

jenkins -P dev --transport websocket who-am-i
jenkins -P dev --transport http who-am-i
jenkins -P dev --transport auto who-am-i
jenkins -P dev --ca-cert /secure/company-ca.pem who-am-i
jenkins -P dev --ca-cert /secure/company-ca.pem \
  --client-cert /secure/client-chain.pem --client-key /secure/client-key.pk8 who-am-i
jenkins -P dev --proxy http://proxy.example:3128 who-am-i
jenkins -P dev --no-proxy who-am-i
jenkins -P dev --connect-timeout 15 --timeout 120 build run my-job --wait

# 由 Jenkins 的 X-SSH-Endpoint 发现真实端口，复用 OpenSSH 的 agent、known_hosts 等能力
jenkins -P dev --transport ssh --ssh-user alice --identity ~/.ssh/id_ed25519 who-am-i
jenkins -P dev --transport ssh --ssh-user alice --strict-host-key who-am-i
jenkins -P dev --transport ssh --ssh-user alice \
  --known-hosts /secure/jenkins-known-hosts --strict-host-key who-am-i
```

- Profile 支持 `--token-env` / `--token-file`（配合 `--user`）、
  `--auth-file`、`--bearer-env` / `--bearer-file`；认证来源互斥。
- 全局 `--auth` / `--bearer` 或完整的用户/令牌环境变量对覆盖 Profile 认证；
  请勿在切换环境后遗留不相干的全局认证变量。
- 显式 `--auth` / `--bearer` 优先于环境认证，即使环境中只残留一半凭据也能覆盖。
  未显式覆盖时，缺少配对的用户/令牌会报错，不会偷偷匿名连接。
- 默认验证 TLS；支持企业 CA。`--insecure` 仅对单次调用有效并输出警告。
- 支持 HTTP(S) 代理和 WebSocket CONNECT，统一读取 HTTP_PROXY/HTTPS_PROXY/ALL_PROXY
  及 NO_PROXY（也支持小写形式、域后缀、端口和 CIDR）。
  显式 `--proxy` 覆盖 NO_PROXY，`--no-proxy` 禁用全部代理；
  Profile 可保存无凭据 proxy URL，代理凭据应放环境变量，避免写进配置。
- 企业双向 TLS 使用 PEM 证书链及未加密 PKCS#8 PEM key；
  `--client-cert`、`--client-key` 可作为 Profile 文件引用保存。
- SSH 默认 `accept-new`：接受新主机、拒绝变更的主机密钥；
  `--strict-host-key` 要求预先信任。不会静默忽略已变更的主机密钥。
  可用 `--known-hosts` / `--ssh-config` 隔离信任和 SSH 设置；
  显式 `-i` 不回退到不相关默认身份。
- `--connect-timeout` 控制连接/探测；`--timeout` 控制远程执行阶段（含传输建立）。
- Ctrl-C 返回 130，超时返回 124。断线或超时后，写操作可能已经执行，
  客户端**不会重试**；请先查询状态。`build -s` 的连接中断由 Jenkins 处理为取消，
  `-f` 不取消构建。
- WebSocket HTTP 握手失败匹配发行版官方客户端：2.475 起返回 15，更早返回 255；
  版本未知时采用当前客户端规则。失败后最多进行一次不带 Authorization 的版本查询，
  不会重新执行命令。非 Jenkins HTTP duplex 返回 3；
  传输失败或无 EXIT 断线返回 255。服务端命令退出码原样保留。

## 版本兼容性与边界

目标覆盖 **2023 年以来的 Jenkins LTS/weekly**，不要求字面复刻 Java 参数语法。
自动识别 `X-Jenkins`，结合协议策略选择传输；未知版本继续进行能力探测。
命令列表及其选项以连接的服务器为准，不假设所有版本安装了相同插件。

详见 [兼容性与验证](docs/compatibility.md) 和
[实测原始结果](docs/lts-results.json)。
二次审计发现及修复记录见 [功能等价审计](docs/parity-audit.md)。
新增真实 E2E 的场景、执行及报告说明见 [tests/e2e/README.md](tests/e2e/README.md)；
发布流程和门禁见 [docs/releasing.md](docs/releasing.md)。
Linux 真实服务端完整 E2E 已覆盖 LTS **2.375.4、2.426.3、2.479.3、2.580.3**：
每版本 110 场景，共 **440 passed / 0 failed / 0 skipped**，包含真实 SSH 和结果物全流程。
首次干净提交基线为 `2d5963e`；正式 Release 流水线仍会对发行提交重新运行完整验证。

当前不宣称已穷举验证所有 Jenkins/插件命令。远程命令透传完整保留协议能力，
不等于每种插件、代理、认证插件组合都经过测试。
只支持当前官方 Plain CLI / SSH，不恢复官方已移除的 Remoting；
依赖 Remoting 客户端文件通道的旧插件命令仍然无法执行。

## 开发与验证

```sh
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --locked
cargo build --release --locked
jenkins completions bash > jenkins.bash

# 仅测试脚本需要 Docker、Python 3 和 Java（官方 CLI 用作对照）
python3 scripts/lts_matrix.py
python3 scripts/lts_matrix.py --image jenkins/jenkins:2.426.3-lts-jdk17
```

矩阵测试为每个版本创建临时、带认证的容器，仅绑定 loopback，并在结束后清理自己
创建的容器/匿名卷。旧版本仅用于兼容测试，不应部署到不可信网络。
生产 Rust 客户端不会下载或执行 Java CLI。

MIT；Jenkins 协议参考和署名见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
