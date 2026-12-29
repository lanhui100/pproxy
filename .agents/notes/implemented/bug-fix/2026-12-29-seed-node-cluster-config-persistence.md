# Agent Note: 种子节点落盘集群成员配置并补齐自检哨兵

Status: implemented

## Problem

devserver 作为集群种子节点长期缺少 `~/.pony/cluster.json`，`pproxy cluster status` 显示「尚未配置对等节点」，桌面端与状态大盘因此看不到 preprod / tencent 两个备灾节点，表现为「节点下线」的假象。根因是 `pproxy cluster token-create` 只在内存中随机生成 `cluster_auth_key` 并签发加入令牌，从不把成员配置落盘；只有执行 `cluster join` 的工作节点才会写 `cluster.json`，于是签发令牌的种子节点自身反而永远不是集群成员。同时仓库自带的 `scripts/self-check-pproxy.sh` 只检查端口归属、合规出口计数与 journal 哨兵，不校验集群成员配置，且 `systemd/pproxy-self-check.timer` 从未安装，异常无法被周期性发现。

## Decision

1. **`pproxy cluster token-create` 同步落盘本机 `~/.pony/cluster.json`**（`crates/cli/src/cmd/cluster.rs`）：写文件抽为 `write_cluster_config`（0600 权限），与 `cluster join` 共用。若本机已有 `cluster_auth_key` 则沿用既有密钥（不轮换，避免把已入网节点踢下线）；`seed_addr` 只在既有配置已有合法值时保留，绝不把本机地址写成对等节点。
2. **`scripts/self-check-pproxy.sh` 增加第 4 类哨兵**：`~/.pony/cluster.json` 必须存在、权限为 `600`、JSON 合法且 `cluster_auth_key` 非空；任一不满足硬失败并返回非零退出码。
3. **安装 `pproxy-self-check.timer` 到 devserver systemd**，每 10 分钟执行一次自检；`cluster status` 的空对等节点提示区分「cluster.json 缺失」与「已配置但无 seed_addr」。

## Alternatives considered

- **只在运维侧手工补写 dev 的 cluster.json**：只能消除当下症状，种子节点生成令牌后仍不会成为成员，换机或重装即复发，且无任何机制能发现该缺失。否决。
- **让 `token-create` 每次轮换新密钥并强制覆盖本机 `cluster.json`**：签发新令牌时会立刻更换密钥，已入网的 preprod / tencent 将因 HMAC 票证失配而集体下线，破坏面大于收益。否决；改为复用既有密钥。
- **让 `token-create` 把种子节点自身地址写入 `seed_addr`**：`serve` 会把 `seed_addr` 当作远程对等节点并派生 ha-forwarder，指向自身会形成自环转发。否决；仅保留既有对等地址。

## Consequences

- 种子节点执行一次 `token-create` 后本机即成为正式集群成员，`cluster status` / 桌面端可正常显示对等节点；
- 自检脚本对集群配置缺失给出非零退出码，配合已安装的 timer 每 10 分钟兜底巡检；
- 已入网节点的 `cluster_auth_key` 不受重复签发令牌影响。
