# Debian x86-64 浏览器与常驻宿主验证

[测试入口](../TESTING.md) · [Linux 检查脚本](../../scripts/verify-linux-portability.sh) · [WSL2 记录](2026-12-29-linux-portability.md)

## 固定基线

在 Debian 13 x86-64 上验证了 [PR #248 的 ec09733](https://github.com/s772Au/HyperReactor/commit/ec09733529d2e4b3042955a355e272ac3c6892c9)。使用 Rust 1.101.0、Node.js 24.22.3、npm 11.19.1 和发行版 Chromium `156.0.8078.79-1~deb13u1`。浏览器使用隔离的无头会话。各组有重叠，表内计数按入口分别记录。

| 入口 | Debian 结果 |
| --- | --- |
| `bash scripts/verify-linux-portability.sh` 第 1 至 7 步 | 全特性全目标编译通过，9 组定向检查通过 32 项 |
| 第 8 步的 `npm test` | Rust 34 组通过 1344 项，忽略 1 项微基准。桌面适配器 11/11 |
| 第 9 步的启动、`test:adapter:linux`、`test:host-process:linux` | 分别通过 2/2、60/60、7/7，均无跳过 |
| `npm run test:resident` | Release 通过 12 项，忽略 15 项浏览器测试 |
| Release 全特性的 `acceptance_wave2` 和 `verify_resident` | 分别通过 7/7 和 14/14 |
| `node --test browser/adapter-scene.test.mjs` | 合成场景 29/29 |
| `HRT_TEST_CHANNEL=system-chromium node --test browser/adapter-viewport.test.mjs` | 原生视口 3/3 |

原脚本在第 8 步退出 1。Node 24 使用 spec 汇总，原计数器只识别 TAP，把桌面测试读成了零项。修正计数器后，用原始日志复核第 8 步，在同一份 PR 代码上续跑第 9 步。以上是分段验证结果。更新基线时需要重新核对测试总数。

## 浏览器证据的边界

`HRT_TEST_CHANNEL=system-chromium npm run test:ring2` 实际运行 1 项，失败 1 项。本机浏览器策略在加载 `check-reaction.html` 时返回 `net::ERR_BLOCKED_BY_ADMINISTRATOR`，尚未到达面板时间断言。另 14 项也使用本地文件页面，本次没有运行。保留原始策略和页面，在获准加载测试文件的环境中先核对 `BROWSER` 和 `panel_applied_before_completion=true`，再验证其余页面用例。

[1701007](https://github.com/s772Au/HyperReactor/commit/170100781d16555ef10905ffca78b1e8002e983c) 新增的 `linux_system_chromium_identity` 在默认策略下执行 1 项并通过。真实宿主打开 `about:blank`，没有 Trigger、模型请求或已执行的页面动作。握手结果与系统版本一致，进程正常退出。

```text
BROWSER {"channel":"system-chromium","product":"Chrome/156.0.8078.79","version":"156.0.8078.79"}
```

另一次独立诊断尝试在空白页执行捕获，默认策略按 `S01` 拒绝了该动作，`applied=0`。这次诊断没有计入通过数。

[f23810d](https://github.com/s772Au/HyperReactor/commit/f23810d7366990e83702f4a7462709286841bfc1) 的 `bash scripts/test-linux-counts.sh` 在默认输出和 `FORCE_COLOR=1` 下均通过，覆盖空筛选、跳过、额外忽略和不完整汇总。宿主身份检查只确认启动、握手和关闭。页面动作仍需上面的 Ring 2 验证。

PR 的 [Windows x64 Core checks](https://github.com/s772Au/HyperReactor/actions/runs/52652854545) 独立通过，范围为该 PR 的工作流。这里的 Linux 实测不涉及 Windows x86、Arm 或 Windows 托管工作进程。
