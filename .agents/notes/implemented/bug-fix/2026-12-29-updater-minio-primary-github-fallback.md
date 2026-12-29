# Agent Note: 桌面自更新切换为 MinIO S3 主选与 GitHub 备选

Status: implemented

> 相关旧条：[2026-09-26-fix-desktop-updater-feed.md](2026-09-26-fix-desktop-updater-feed.md)、[2026-10-02-github-latest-feed-shadowed-by-cli-release.md](2026-10-02-github-latest-feed-shadowed-by-cli-release.md)、[2026-10-30-feed-parity-monitor.md](../process/2026-10-30-feed-parity-monitor.md)。

## Problem

桌面端自动更新在客户端频繁报 `error sending request for url (https://access.ponygo.fun/dsk/latest.json)`，叠加了四项根因：

1. 旧更新源顺序依赖 GitHub 首选 + 已废弃域名 `dl.ponygo.fun`（CF Access 401）+ 走 Cloudflare 的 `access.ponygo.fun`；GitHub 国内直连不稳定、废弃域名失效、末端 `access.ponygo.fun` 在部分国内网络直连 CF 握手失败，更新器最终只抛出最后一个端点的建连异常。
2. GitHub 仓库旧 Secret `UPDATER_ENDPOINTS` 覆盖了工作流默认端点，持续把已废弃域名打包进发布产物。
3. 代理分流 [engine.rs](../../../desktop/src-tauri/src/proxy/engine.rs) 对 `bypass_set` 做精确匹配而非后缀匹配，与 [pac.rs](../../../desktop/src-tauri/src/proxy/pac.rs) 语义不一致，导致全局模式下国内 `*.ponyjob.top` 更新源仍可能绕行海外隧道。
4. 发布流水线 [desktop-release.yml](../../../.github/workflows/desktop-release.yml) 仍保留废弃的 R2/Vercel `continue-on-error` 步骤，未将发布产物强一致同步至国内直连对象存储。

## Decision

对齐 `pony-speak` / `pony-vesper` 的统一分发方案，将桌面端自更新切为 **国内直连 MinIO S3 主选 + GitHub Releases 备选**，彻底移除已废弃的 `dl.ponygo.fun` 与 CF 分发路径：

1. **对象存储与公网入口**：在 MinIO 集群新建专用桶 `pony-proxy`（匿名策略仅允许 `s3:GetObject`，禁止列桶），在 K8s Ingress `default/minio-s3-public` 暴露 `https://s3.ponyjob.top/pony-proxy/`，签发桶级最小权限 CI 凭据 `pony-proxy-ci` 写入 `MINIO_S3_ACCESS_KEY` / `MINIO_S3_SECRET_KEY`，并删除过时的 `UPDATER_ENDPOINTS` Secret。
2. **客户端更新源与分流**：
   - [tauri.conf.json](../../../desktop/src-tauri/tauri.conf.json) 与 [desktop-release.yml](../../../.github/workflows/desktop-release.yml) 收口为两个端点：`https://s3.ponyjob.top/pony-proxy/latest.json`（主）→ `https://github.com/lanhui100/pproxy/releases/latest/download/latest.json`（备）。
   - [pac.rs](../../../desktop/src-tauri/src/proxy/pac.rs) 将 `s3.ponyjob.top` 纳入直连 bypass，且保持 `github.com` 不在 bypass 中；[engine.rs](../../../desktop/src-tauri/src/proxy/engine.rs) 将 `decide()` 的 bypass 判定改为与 PAC 一致的点边界子域后缀匹配，确保无论白名单还是全局模式，国内 MinIO 主源均直连、GitHub 备选走隧道。
   - [useUpdater.ts](../../../desktop/src/composables/useUpdater.ts) 为检查更新与下载句柄获取加上 15s 超时，保留引擎代理优先 + 直连回落逻辑，并补齐单测 [useUpdater.test.ts](../../../desktop/src/composables/useUpdater.test.ts)。
3. **发布流水线与门禁**：
   - [desktop-release.yml](../../../.github/workflows/desktop-release.yml) preflight 硬校验签名与 MinIO 凭据；构建上传 GitHub Release 后，用 AWS CLI classic 客户端（低并发 + 5 次重试）同步 `.exe` / `.sig` 及改写好镜像 URL 的 `latest.json` 到 `s3://pony-proxy/`（清单 `max-age=0, must-revalidate`，安装包 `immutable`），并回读公网清单核验版本号。
   - [check-update-feed.sh](../../../scripts/check-update-feed.sh) 升级为硬校验 MinIO 主源与 GitHub 备选双通道版本号与产物 URL 可达性（`--github-only` 仅保留给 `cli-release.yml`）。
   - [upgrade.rs](../../../crates/cli/src/cmd/upgrade.rs) 移除已废弃的 `dl.example.com`，改以 `https://s3.ponyjob.top/pony-proxy` 作为默认网关分发源。

## Alternatives considered

- **继续使用 `access.ponygo.fun/dsk/` 并将其加入加速白名单**：仅在用户已开启加速引擎且隧道正常时有效；未开加速或首次安装升级时仍受国内直连 Cloudflare 不稳定影响，不如直接走国内直连 `s3.ponyjob.top` 稳定。
- **修复并恢复 `dl.ponygo.fun`（R2 / Cloudflare Access）**：该域名已确认废弃，维护独立 R2/CF 通道增加运维面，且与同团队 `pony-speak` / `pony-vesper` 已统一的 `s3.ponyjob.top` 体系分裂。
- **复用旧桶 `pproxy-releases/dsk/` 路径**：虽已有内网残留对象，但命名与 `pony-speak` / `pony-vesper` 平铺桶口径不一致，且保留嵌套 `dsk/` 目录容易与历史 `access.ponygo.fun` 清单混淆；新建独立平铺桶 `pony-proxy` 隔离最干净。

## Consequences

- `https://s3.ponyjob.top/pony-proxy/latest.json` 与 `https://github.com/lanhui100/pproxy/releases/latest/download/latest.json` 双通道均已在线对齐 `0.3.68`，`scripts/check-update-feed.sh 0.3.68` 非零退出门禁验证通过。
- 后续新发布的桌面端无论是否开启加速、处于白名单还是全局模式，检查更新都会优先直连国内 MinIO，失败时自动回落到 GitHub Releases。
- 已安装旧版本（0.3.68 及更早）的内置端点列表尚未包含 `s3.ponyjob.top/pony-proxy`，需开启加速完成最后一次自更新（或手动安装新包）以切入新链路。
