# 网关部署

网关（`ps-gateway`）放在家里、和 PS5 同一个局域网，替客户端和 PS5 建立 Remote Play 会话，再把画面、声音和手柄输入转成自己的传输协议，在网关和客户端之间传（需求见 requirements.md 的 FR-GW-*，协议设计见本文最后一节）。客户端在家里直接连网关的局域网 IP，在外面经 Tailscale 连。

- 网关和 PS5 最好都插网线：网关到 PS5 这一段走的是 chiaki 的协议，丢包只能靠 PS5 重发关键帧来补。
- 纯 CPU 转发，不转码，树莓派 4 / 5、NAS、软路由、迷你主机都行。
- 端口：9420，TCP（控制）和 UDP（媒体）都要。网关主机有防火墙时，对局域网和 `tailscale0` 放行这两个端口。

## 安装

两种方式选一种。两种都用宿主机网络：发现和唤醒 PS5 要在局域网里广播。

### systemd

```sh
# 构建（依赖见 README 的“构建”一节）
cargo build --release -p ps-gateway
sudo install -m 755 target/release/ps-gateway /usr/local/bin/
sudo install -m 644 deploy/ps-gateway.service /etc/systemd/system/
sudo systemctl enable --now ps-gateway
journalctl -u ps-gateway -f
```

- 配对记录和网关 ID 存在 `/var/lib/ps-gateway`（服务用 `DynamicUser`，实际路径是 `/var/lib/private/ps-gateway`，权限 700）。
- 要改设置就复制 `deploy/ps-gateway.conf` 到 `/etc/ps-gateway.conf`，改完 `systemctl restart ps-gateway`。

### Docker

```sh
docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml logs -f ps-gateway
```

- 镜像从源码构建（`deploy/Dockerfile`），x86-64 和 ARM64 都行，跨架构用 `docker buildx build --platform linux/amd64,linux/arm64 -f deploy/Dockerfile .`。构建前要按 README 拉好子模块。
- 配对记录在 `ps-gateway` 这个卷里。设置文件挂到容器的 `/etc/ps-gateway.conf`（compose 文件里有注释掉的一行）。
- 国内拉 crates.io 慢的话，构建前给 cargo 配镜像（例如在仓库里放 `.cargo/config.toml` 指向 rsproxy），或者在宿主机上 `cargo build` 好再用 systemd 方式装。

## 配对和日常命令

客户端连上网关后，主机页就是网关的主机列表，配对、唤醒、删除配对、结束保留的会话都在页面上做（见 README 的客户端一节）。命令行也能做同样的事，默认连本机的网关，在别的机器上操作加 `--gateway <地址>`。

```sh
ps-gateway consoles                 # 主机列表：局域网里看到的、配对过的、会话状态
ps-gateway register --host 192.168.1.23 --account-id <PSN 账号 ID> --pin 12345678
ps-gateway wake --mac <MAC>
ps-gateway end --mac <MAC>          # 结束这台主机的会话（包括保留中的）
ps-gateway forget --mac <MAC>       # 删掉网关上的配对
ps-gateway login-pin --mac <MAC> --pin 1234   # PS5 用户的登录密码，PS5 要时网关自动给；不带 --pin 是删掉
```

- PIN 在 PS5 的“设定 → 系统 → 远程游玩 → 关联设备”里。账号 ID 的查法见 README。
- 网关上的配对和客户端本机的配对是两份，各自向 PS5 注册（PS5 的“关联设备”里会多一项）。
- 配对文件里有能远程连 PS5 的密钥：别把数据目录放到共享盘、备份到公开的地方。
- 一台 PS5 同时只有一个控制端：另一台设备连同一台 PS5 时，客户端会提示接管（FR-GW-05）。客户端断开后会话保留一段时间，回来时直接接上，不用重新登录 PS5：时长按客户端设置里的"断开后保持会话"（最多 120 分钟），客户端没说时用网关的 `keep_minutes`（默认 10）。

日志里每 10 秒有一行流的统计，例如：

```
58.6 fps in, 58.5 out, 17.06 Mbit/s; to the wire avg 8.0 ms max 86.0 ms; loss 3.1%, rtt 31.6 ms,
estimate 26.8 Mbit/s, parity 16%, pacing 40.1 Mbit/s, repairs 0 (skipped 0), dropped 0
```

| 字段 | 意思 |
|---|---|
| fps in / out | 从 PS5 收到的帧率 / 发给客户端的帧率 |
| to the wire | 一帧从 PS5 到达网关，到它最后一个包发出去，用了多久（网关增加的延迟，主要是按带宽匀速发送；关键帧大，所以 max 高） |
| loss / rtt | 网关到客户端这一段的丢包率和往返时间 |
| estimate | 客户端估计的这条路能承载的码率 |
| parity | 每帧带的 FEC 冗余比例，随丢包率调整 |
| repairs | 客户端要求补发的包数（FEC 不够时）；skipped 是补发队列已满没理会的请求 |
| dropped | 发送队列排太久、直接丢掉的帧（会告诉 PS5，PS5 改用更早的参考帧）。经常不为 0 说明这条路带宽不够，客户端会收到降档建议 |

## Tailscale

网关所在的机器要在 tailnet 里（FR-GW-07）。客户端在外面填网关的 MagicDNS 名称或 `100.x` 地址。

- **装在宿主机上**（推荐）：按 Tailscale 官方说明装好，`sudo tailscale up`。网关监听所有网卡，不用额外配置。
- **装在容器里**：`TS_AUTHKEY=tskey-auth-... docker compose -f deploy/docker-compose.yml --profile tailscale up -d`。容器同样用宿主机网络，并且用内核 TUN（`TS_USERSPACE=false`），网关的套接字才能收到 tailnet 的包。
- **兼任子网路由**：网关这台机器可以同时把家里的网段发布到 tailnet，客户端在外面也能直接连 PS5（不经网关的直连模式）。宿主机上 `sudo tailscale up --advertise-routes=192.168.1.0/24`（容器里用 `TS_ROUTES`），打开 IP 转发（`net.ipv4.ip_forward=1`），再到管理后台批准这条路由。
- **Headscale**：`tailscale up --login-server=https://<你的 headscale>`（容器里放进 `TS_EXTRA_ARGS`）。网关本身不关心控制服务器是谁。下面的 Peer Relay 要控制服务器支持对应的授权，Headscale 目前是否支持没查到确切说法，用之前先看它的发布说明。

网关不做账号和授权（FR-CON-05）：能连到它的设备都能用，包括接管正在串流的 PS5。外网谁能连由 tailnet 成员和 ACL 决定；网关只接受来自私有地址、链路本地地址、Tailscale 地址（`100.64.0.0/10`，以及 `fd7a:115c:a1e0::/48` 所在的 ULA 段）和本机的连接，公网地址来的一律不理。所以在家里用 IPv6 连网关时要填它的 IPv4 局域网地址或 Tailscale 地址，运营商下发的公网 IPv6 地址连不上。

### 判断走的是哪条路

```sh
tailscale ping <客户端或网关的名字>
```

- `via <公网 IP:端口>`：直连，最好。
- `via peer-relay`：经 Peer Relay 中转，UDP，延迟加一点，不影响抖动。
- `via DERP(<区域>)`：经 DERP 中转。DERP 是 TCP，丢一个包后面的包都要等它重传，M0 实测（docs/m0.md 第 9 项）帧到达间隔 p99 有 35 ms。网关对 DERP 路径会主动压低码率（默认上限 6 Mbit/s）。

在国内，家宽和蜂窝网络常常打不通直连，经常落到 DERP。用一台国内云服务器做 Peer Relay，可以把这种情况换成 UDP 中转。

## Peer Relay（国内云服务器）

Peer Relay 是 tailnet 里的一台普通设备，替打不通直连的两端转发 UDP（Tailscale 1.86 起支持）。已经自建了 DERP 的那台云服务器可以直接兼任。

1. 云服务器上装 Tailscale（1.86 以上）并登录 tailnet，给它打个标签，例如在 ACL 的 `tagOwners` 里定义 `tag:relay`，再 `sudo tailscale up --advertise-tags=tag:relay`。
2. 开启中继，选一个 UDP 端口：

   ```sh
   sudo tailscale set --relay-server-port=40000
   ```

3. 云服务器的安全组和防火墙放行这个 UDP 端口（入方向）。
4. 在 tailnet 的访问策略里加一条授权，允许你的设备经它中转：

   ```json
   "grants": [
     {
       "src": ["autogroup:member"],
       "dst": ["tag:relay"],
       "app": { "tailscale.com/cap/relay": [] }
     }
   ]
   ```

   `src` 也可以收窄成网关和客户端的标签。
5. 在客户端上 `tailscale ping <网关>`，看到 `via peer-relay` 就是走上了。打通直连的时候 Tailscale 仍然优先直连。

- 云服务器在 NAT 后面、自动发现不了公网地址时，用 `--relay-server-static-endpoints=<公网IP>:40000` 指定。
- 停用：`sudo tailscale set --relay-server-port=""`。

### 流量成本估算

经中继时，串流的每个字节都要从云服务器发出去一次（网关 → 中继 → 客户端；手柄输入和反馈的反方向流量很小，可以忽略）。云服务器一般只对出方向收费，所以每小时的流量大约是：

```
每小时 GB ≈ 码率（Mbit/s）× 3600 ÷ 8 ÷ 1000 ×（1 + FEC 冗余）
```

| 档位 | 码率 | FEC 冗余 10–25% 时每小时流量 |
|---|---|---|
| 1080p60 高 | 15 Mbit/s | 7.4–8.4 GB |
| 1080p60 | 10 Mbit/s | 5.0–5.6 GB |
| 720p60 | 6 Mbit/s | 3.0–3.4 GB |
| 540p60 | 2.5 Mbit/s | 1.2–1.4 GB |

- **按固定带宽、不限流量的套餐**（常见于轻量应用服务器）：费用固定，只要峰值带宽够（1080p 15 Mbit/s 加冗余要 20 Mbit/s 左右，同时串流的人数乘上去）。注意“峰值带宽”往往不保证。
- **按流量计费**：按每小时流量乘单价算。以单价 0.8 元/GB 为例（这是假设，以云厂商当前价格为准），1080p 15 Mbit/s 每小时约 6–7 元，720p 约 2.4–2.7 元。每天玩 2 小时、一个月 30 天，1080p 是 350–400 元，720p 是 140–160 元；这种情况下买固定带宽套餐通常更划算。
- 打通直连的时间段不经中继，不产生这部分流量。

## 传输协议（概要）

给想看日志或改代码的人。代码在 `crates/gwproto`（协议，客户端和网关共用）和 `gateway/`。

- 控制：TCP 9420 上一行一个 JSON（`gwproto::api`）。客户端发 `stream` 请求，拿到会话 ID 和令牌，再用 UDP 连媒体。
- 媒体：UDP 9420，每个包不超过 1200 字节，放得进 Tailscale 的 1280 MTU。
  - 视频按帧切片，每块最多 64 片，按丢包率配 Reed-Solomon 冗余（关键帧多配）；块凑不齐时客户端按块要补片，网关现算新的冗余片发过去；一帧等到期限（默认 60 ms，关键帧 4 倍）还没齐就放弃，告诉网关，网关转告 PS5。
  - 网关按带宽估计匀速发送；发送队列积压超过 100 ms 时新帧直接不发（告诉 PS5），不让延迟累积。
  - 声音每包带上前两帧；手柄输入每包带最近 4 个状态，没变化时 50 ms 发一次心跳。网关 200 ms 收不到客户端的包就松开所有按键（输入看门狗）。
  - 客户端换了地址（换网、NAT 重新映射）后，网关收到它的下一个包就改发新地址。
- 带宽：开始前发一串探测包量这条路的带宽，选档位；串流中客户端按时延梯度和接收速率估计带宽，连续几秒不够时网关建议降档，客户端同意后网关用新档位重建 PS5 会话。
