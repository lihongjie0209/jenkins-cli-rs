# 发布流程

公共仓库：https://github.com/lihongjie0209/jenkins-cli-rs

**代码公开、本地通过或已有版本号都不代表发布验证完成；以 Release 所附验证证据为准。**
首次扩展 E2E 实测 428 个场景中有 7 个失败、4 个 SSH 跳过；
这些历史结果没有被算作发布通过。修复后的完整 clean-commit 回归必须重新执行。

后续已在干净提交 `2d5963eded87e5ab84354cb05d2ef98a4f2d7867` 完成
四版本 **440/440 通过、零失败、零跳过**，发布门禁接受。
正式发布仍必须对实际发行 commit 再次执行该门禁，不借用其他 commit 的报告。

## 一键发布

在 GitHub Actions 中手动运行 **Release**，输入 `v0.1.0`。
也支持已有 `v*` tag 触发，但推荐手动执行：流程直到所有验证成功后才创建正式 tag/Release。

流程：

1. 校验 tag 是稳定语义版本，且与 Cargo.toml 完全一致。
2. Rust 格式、Clippy、单元/集成测试通过。
3. 从该 commit 的干净 checkout 构建 CLI，运行完整默认 E2E：
   Jenkins 2.375.4、2.426.3、2.479.3、2.580.3（执行时仍校验观察到的版本）。
4. `scripts/check_release_readiness.py` 拒绝：
   - 部分运行、过滤场景、缺失版本、重复测试、汇总与明细不一致；
   - 任意 failed 或 skipped；
   - Git commit 不一致、dirty/未知工作区；
   - 缺失被测二进制 SHA256 或不可变镜像 digest。
5. Linux x86-64、Windows x86-64、macOS ARM64/x86-64 构建。
6. 归档二进制与许可文件，生成 `SHA256SUMS`。
7. 再次校验证据后，发布该确切 commit；不覆盖已有 Release。

Release 附带压缩包、checksums 和 E2E JSON 报告。
跨平台构建失败或真实 SSH 尚未验证时，都不会发布。

## 手动验证

```sh
cargo test --locked
python3 -m unittest discover -s tests/e2e -p 'test_*.py' -v
python3 -m unittest discover -s tests -p test_release_tools.py -v
python3 scripts/lts_matrix.py --pull --output artifacts/e2e-results.json
python3 scripts/check_release_readiness.py \
  --report artifacts/e2e-results.json --commit "$(git rev-parse HEAD)"
```

本地未提交更改时，E2E 仍可用于研发，但不能作为发布证据。不要通过伪造
`git_dirty=false`、删除失败项、只运行筛选子集或把 skipped 改成 passed 绕过门禁。
不适用功能若要排除在发行承诺之外，必须显式修改并审查测试/发行范围，而不是隐去结果。

## 二进制运行要求

- Linux GNU 包需要兼容的 glibc 和 OpenSSL 运行库；使用 Ubuntu 22.04 构建，
  不宣称是 musl 静态二进制。
- macOS/Windows 使用系统 TLS；压缩包目前不包含 Apple Developer ID/
  Windows Authenticode 商业代码签名。
- `SHA256SUMS` 用于下载完整性校验，不等于平台代码签名或 CA 证书。
- WebSocket/HTTP 不依赖 Java；SSH 需要本机 OpenSSH。

不会自动向 crates.io 发布，也不会把测试私钥、Token 或原始临时目录作为 Release 资产。
