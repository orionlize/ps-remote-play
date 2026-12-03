# 网关部署

网关（`ps-gateway`）放在家里、和 PS5 同一个局域网，替客户端和 PS5 建立 Remote Play 会话，再把画面、声音和手柄输入转成自己的传输协议，在网关和客户端之间传（需求见 requirements.md 的 FR-GW-*，协议设计见本文最后一节）。客户端在家里直接连网关的局域网 IP，在外面经 Tailscale 连。

- 网关和 PS5 最好都插网线：网关到 PS5 这一段走的是 chiaki 的协议，丢包只能靠 PS5 重发关键帧来补。
- 纯 CPU 转发，不转码，树莓派 4 / 5、NAS、软路由、迷你主机都行。
- 端口：9420，TCP（控制）和 UDP（媒体）都要。网关主机有防火墙时，对局域网和 `tailscale0` 放行这两个端口。

## 安装

三种方式选一种。都用宿主机网络：发现和唤醒 PS5 要在局域网里广播。

### 发布包

[Releases](https://github.com/orionlize/tether-ps5/releases) 里有 x86_64 和 aarch64（树莓派 4 / 5 用 aarch64）的 `tether-ps5-gateway` 包：

```sh
sudo apt install ./tether-ps5-gateway_*.deb           # Debian 12+、Ubuntu、Raspberry Pi OS
sudo pacman -U tether-ps5-gateway-*.pkg.tar.*         # Arch Linux / Arch Linux ARM
sudo dnf install ./tether-ps5-gateway-*.rpm           # Fedora
sudo systemctl enable --now ps-gateway
```

- 包把 `ps-gateway` 装到 `/usr/bin`，服务文件和下面 systemd 方式的一样，不会自动启动。设置文件的样例在 `/usr/share/doc/tether-ps5-gateway/ps-gateway.conf`。
- 别的发行版用 `tether-ps5-gateway-*-linux-<架构>.tar.gz`：里面是二进制、服务文件和设置样例，按下面 systemd 方式装（运行时要 OpenSSL 3 和 Opus）。

### systemd（从源码）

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
ps-gateway register --host 192.168.1.23 --account-id <PSN 账号 ID> --pin 12345678 [--name 客厅PS5]
ps-gateway import                   # 把这台电脑（客户端、probe）的配对交给网关，不用再配对；--mac 只交一台
ps-gateway wake --mac <MAC>
ps-gateway end --mac <MAC>          # 结束这台主机的会话（包括保留中的）
ps-gateway forget --mac <MAC>       # 删掉网关上的配对
ps-gateway edit --mac <MAC> --name 书房PS5 --note 楼上那台   # 改主机名和备注；--note "" 删掉备注
ps-gateway login-pin --mac <MAC> --pin 1234   # PS5 用户的登录密码，PS5 要时网关自动给；不带 --pin 是删掉
```

- PIN 在 PS5 的“设定 → 系统 → 远程游玩 → 关联设备”里。`--name` 是给这台 PS5 起的名字（最多 32 个字），不填就用 PS5 自己报的名字；客户端添加主机时填的名称也是这个。账号 ID 的查法见 README。
- 网关上的配对和客户端本机的配对是两份。在网关上配对（客户端连着网关时点“配对”，或 `register`）是网关自己向 PS5 注册，PS5 的“关联设备”里会多一项。
- 客户端已经和 PS5 配对过的话，那份配对会直接交给网关（同步）：客户端连上网关、拿到它的主机列表后，自动把本机有、网关没有的配对一台一台送过去，不用点。没同步成的（网关出错），主机页上这台 PS5 有“同步到网关”按钮，点一下再试；也可以在那台电脑上运行 `ps-gateway import --gateway <网关地址>`（读 `~/.config/ps-streaming/hosts`）。网关存下同一份密钥（连同记住的登录密码），之后两边都能用，“关联设备”里还是一项；在 PS5 上删掉这一项，两边一起失效。
  - 网关已经有这台 PS5 的配对时不覆盖，命令行加 `--replace` 才覆盖（客户端里先删掉网关的配对再点“同步到网关”）。
  - 在客户端里删掉网关上的配对后，这台电脑不会再自动把它送回去（下次启动也不会，记在 `~/.config/ps-streaming/gateway-sync-skipped`）；点“同步到网关”就又交过去，之后恢复自动。
  - 密钥只往网关送：网关不会把配对发回给任何人。经 Tailscale 连网关时一路加密；在家里填局域网 IP 连网关时，同步这一次密钥是在家里局域网上明文传的。
  - 搬到新网关（比如部署到树莓派）时，也可以直接把旧数据目录里的 `hosts/*.conf` 拷到新网关的数据目录（权限 600）。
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

## 运维网页

用浏览器打开 `http://<网关地址>:9420/`（和控制连接同一个端口，MagicDNS 名、Tailscale IP、局域网 IP 都行；手机也能看），每 2 秒刷新一次：

- 运行状况：版本、运行时长、CPU、内存、CPU 温度、数据目录所在磁盘、默认路由那块网卡的收发速率、有线还是无线。
- PS5：每台的状态、IP、是否配对、上次在局域网里应答的时间，以及网关 ping 它的延迟。
- 会话：谁在串流、走哪条路（直连、Peer Relay、DERP）、档位，最近 5 分钟的帧率、码率、丢包和往返时间曲线；保留中的会话显示倒计时。
- 健康检查（每 10 秒一次，最严重的排前面），不对时给出建议，能用命令修的直接给命令：CPU 温度、内存、磁盘、UDP 收包丢弃（`rmem_max` 太小时建议调大）、客户端走 DERP、网关用无线或没有默认路由、Tailscale 不在线（在线时显示它的地址）、局域网发现没有应答、发送队列丢帧、时钟没同步。
- 最近事件和告警：会话开始、接管、断开、保留和过期，唤醒、配对、同步、删除配对，以及网关的 warn / error 日志，按天分组，一样的事件 1 分钟内合成一条。网关只在内存里存最近 500 条，重启就清空；完整日志看 `journalctl -u ps-gateway`（Docker 是 `docker compose logs ps-gateway`）。

网页只读：配对、唤醒、结束会话这些还在客户端里做。它不显示配对密钥和登录密码，不加载任何外部资源，也不另设密码：能连到网关 9420 端口的设备都能看到主机名、设备名、IP 和事件，靠 Tailscale ACL 和家里局域网把关。为防 DNS 重绑定，只回答用 IP、单段主机名或 `.local` `.lan` `.home` `.internal` `.localdomain` `.home.arpa` `.ts.net` 结尾的名字访问的请求，其他 Host 一律 421。

网关 ping PS5 用的是不需要 root 的 ICMP 套接字，要求运行网关的用户组在 `net.ipv4.ping_group_range` 里（多数发行版默认 `0 2147483647`，即都允许）。不允许时 PS5 的延迟显示“--”，其他照常。

## Tailscale

网关所在的机器要在 tailnet 里（FR-GW-07）。客户端在外面填网关的 MagicDNS 名称或 `100.x` 地址。

- **装在宿主机上**（推荐）：按 Tailscale 官方说明装好，`sudo tailscale up`。网关监听所有网卡，不用额外配置。
- **装在容器里**：`TS_AUTHKEY=tskey-auth-... docker compose -f deploy/docker-compose.yml --profile tailscale up -d`。容器同样用宿主机网络，并且用内核 TUN（`TS_USERSPACE=false`），网关的套接字才能收到 tailnet 的包。
- **兼任子网路由**：网关这台机器可以同时把家里的网段发布到 tailnet，客户端在外面也能直接连 PS5（不经网关的直连模式）。宿主机上 `sudo tailscale up --advertise-routes=192.168.1.0/24`（容器里用 `TS_ROUTES`），打开 IP 转发（`net.ipv4.ip_forward=1`），再到管理后台批准这条路由。
- **Headscale**：`tailscale up --login-server=https://<你的 headscale>`（容器里放进 `TS_EXTRA_ARGS`）。网关本身不关心控制服务器是谁。下面的 Peer Relay 要控制服务器支持 grants，Headscale 从 0.29.0 起支持。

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

Peer Relay 是 tailnet 里的一台普通设备，替打不通直连的两端转发 UDP。Tailscale 1.86 起支持，免费版也能用。Tailscale 按“直连 → Peer Relay → DERP”的顺序选路：能直连时不经过它，只有打不通时才用它代替 DERP。

转发的是 WireGuard 加密后的包，中继看不到串流内容，也拿不到配对密钥。它和网关是两回事：中继不用装 `ps-gateway`，网关也不用放在云上。

### 什么时候需要

- 运维网页的健康检查报“客户端走 DERP”，或者会话一栏的路径显示 DERP。
- 客户端串流浮层的路径是 DERP，档位被压到 720p。
- 在外面运行 `tailscale ping <网关>`，一直是 `via DERP(...)`，没有变成 `via <IP:端口>`。

偶尔走一次 DERP 不用管，Tailscale 过几秒会自己打通直连。常用的网络（比如公司、手机热点）总是走 DERP，才值得部署。

### 选云服务器

- **地域和线路**：选离你家和你常在的地方都近的地域，最好是 BGP 多线（三网都直连），否则跨运营商那一段反而更慢。买之前先从家里和手机热点各 `ping` 一下厂商给的测速 IP，两边的 RTT 加起来就是中继多出来的延迟，最好在 30 ms 以内。
- **带宽**：1080p 要 20 Mbit/s 左右的出方向带宽，720p 约 8 Mbit/s；两个人同时串流就翻倍。计费方式见下面的“流量成本估算”。
- **配置**：只是转发 UDP，CPU 和内存都用得很少，最低配置（1 核 1 GB）就够；系统用 Tailscale 支持的 Linux 发行版就行。
- **UDP**：部分运营商对 UDP 限速。部署好后用下面的方法验证，跑一局 1080p 看丢包，不行就换一家或换个地域。
- 已经自建了 DERP 的那台云服务器可以直接兼任中继。

### 部署

下面用 `tag:relay` 标中继，用 `tag:ps-gateway` 标网关（网关没打标签时，把下面的 `tag:ps-gateway` 换成它的主机名或 Tailscale IP）。

1. **定义标签**：在 tailnet 的访问策略里加上：

   ```json
   "tagOwners": {
     "tag:relay":      ["autogroup:admin"],
     "tag:ps-gateway": ["autogroup:admin"]
   }
   ```

2. **装 Tailscale（1.86 以上）并登录**：

   ```sh
   curl -fsSL https://tailscale.com/install.sh | sh
   sudo tailscale up --auth-key=tskey-auth-... --advertise-tags=tag:relay --hostname=relay \
     --netfilter-mode=off --accept-dns=false
   ```

   - **别漏了最后两个参数，否则可能 SSH 不上。** Tailscale 默认往 iptables 里加规则，丢掉所有“源地址在 `100.64.0.0/10`、又不是从 `tailscale0` 进来”的包。国内云厂商自己的服务就用这段地址：阿里云网页里的远程连接（Workbench）从 `100.104.0.0/16` 连 SSH，内网 DNS 是 `100.100.2.136`、`100.100.2.138`。规则一加，这些连接和 DNS 回包就都被丢了。中继只转发 UDP，用不到这些规则，所以用 `--netfilter-mode=off` 关掉；`--accept-dns=false` 让它不去改 `/etc/resolv.conf`。
   - 已经连不上的话：从云控制台的 VNC 登录（阿里云叫“VNC 远程连接”，不是 Workbench），`sudo tailscale down`，再带上这两个参数重新 `up`。第一次执行前最好另开一个 SSH 会话留着。
   - 认证密钥在管理后台“Settings → Keys”生成，勾上 `tag:relay`。用密钥登录不用开浏览器，适合云服务器。打了标签的设备默认不会过期，不用定期重新登录。
   - 国内服务器访问 `pkgs.tailscale.com` 慢时，到 `https://pkgs.tailscale.com/stable/#static` 下载静态包，传到服务器上解压，按包里的 systemd 说明装上。
   - 控制服务器在境外，登录或同步老是失败的话，考虑 Headscale（见上一节）。
   - 网关和客户端也要 1.86 以上：`tailscale version` 看一下。

3. **开启中继**，选一个 UDP 端口：

   ```sh
   sudo tailscale set --relay-server-port=40000
   ```

   设置会被 tailscaled 记住，重启后仍然生效。

4. **放行端口**：云服务器控制台的安全组（防火墙）加一条入方向规则，UDP 40000，来源 `0.0.0.0/0`（IPv6 也开的话再加 `::/0`）。系统里也开着防火墙的话一并放行：

   ```sh
   sudo ufw allow 40000/udp                                                         # Ubuntu / Debian
   sudo firewall-cmd --permanent --add-port=40000/udp && sudo firewall-cmd --reload # CentOS / Rocky / Alibaba Cloud Linux
   ```

   来源不能只填 tailnet 的地址：两端是用公网地址连中继的。

5. **加授权**：在访问策略里加一条 grant。`src` 是需要经中继转发的设备，`dst` 是中继：

   ```json
   "grants": [
     {
       "src": ["tag:ps-gateway", "autogroup:member"],
       "dst": ["tag:relay"],
       "app": { "tailscale.com/cap/relay": [] }
     }
   ]
   ```

   - 打了标签的设备不属于 `autogroup:member`，所以网关的标签要单独写进 `src`，否则只有网关一端能被中继，另一端分配不到。
   - 不要把 `src` 写成 `"*"`：那样 tailnet 里所有设备都会尝试经它中转，流量全算在这台云服务器头上。
   - 这条授权只管“能不能用中继”，不用另外给中继开访问权限；客户端和网关之间本来要的访问规则（9420 端口）照旧保留。

6. **验证**：在外面（最好用手机热点，最容易打不通直连）连上 tailnet，在客户端上：

   ```sh
   tailscale ping <网关>           # 看到 via peer-relay 就对了
   tailscale status | grep peer-relay
   ```

   `tailscale status` 里那一行形如 `active; peer-relay 1.2.3.4:40000:vni:7, tx ... rx ...`。然后连网关串流一局，客户端浮层和运维网页的路径应该显示 Peer Relay，“自动”档位回到 1080p 10 Mbit/s。

### 可选设置

- **公网地址发现不了**：云服务器一般能自动发现自己的公网 IP。用了端口转发、负载均衡，或者中继在家里的 NAT 后面时，要手动告诉它：

  ```sh
  sudo tailscale set --relay-server-port=40000 --relay-server-static-endpoints="203.0.113.10:40000,[2001:db8::1]:40000"
  ```

  传空字符串清掉。

- **UDP 收发缓冲区**：中继只转发，一般不用调。同时串流的人多、`netstat -su` 里的 `receive buffer errors` 一直在涨时，调大缓冲区：

  ```sh
  echo -e 'net.core.rmem_max=7340032\nnet.core.wmem_max=7340032' | sudo tee /etc/sysctl.d/99-relay.conf
  sudo sysctl --system
  ```

- **看转发了多少**：`tailscale metrics print | grep peer_relay` 里的 `tailscaled_peer_relay_forwarded_bytes_total` 是中继转发的累计字节数（tailscaled 重启后清零）。按月看出方向总流量用 `vnstat`，再在云厂商控制台设流量或费用告警。

- **Docker**：中继也可以用 `tailscale/tailscale` 镜像跑，用宿主机网络，`TS_EXTRA_ARGS=--advertise-tags=tag:relay`，启动后 `docker exec <容器> tailscale set --relay-server-port=40000`。容器的状态目录要挂卷，不然重建容器后设置会丢。

- **Headscale**：0.29.0 起支持 grants 和 `tailscale.com/cap/relay`，写法和上面一样；更早的版本不支持，升级时要一个小版本一个小版本地升。

- **停用**：`sudo tailscale set --relay-server-port=""`，再从访问策略里删掉那条 grant。

### 排查

| 现象 | 看什么 |
|---|---|
| `tailscale ping` 一直走 DERP | 两端和中继的 `tailscale version` 是否都 ≥ 1.86；grant 的 `src` 是否同时包含网关和客户端（网关打了标签时 `autogroup:member` 不包含它）；中继在 `tailscale status` 里是否在线 |
| 中继在线，还是走 DERP | 安全组和系统防火墙是否放行了这个 UDP 端口、来源是否是 `0.0.0.0/0`；在家里的电脑上用 `nc -u <公网IP> 40000` 发点东西，同时在中继上 `sudo tcpdump -ni any udp port 40000` 看能不能收到 |
| 能走 Peer Relay，但丢包多、码率上不去 | 云服务器的出方向带宽是否够（轻量服务器的“峰值带宽”常常不保证）；运营商是否限 UDP；运维网页里的 RTT 是否明显高于直连，是的话换离两端更近的地域 |
| 时好时坏，晚上更差 | 跨运营商拥塞：换 BGP 多线的机房，或者换成和你家同一运营商的地域 |
| 家里在局域网，却也走了中继 | 正常情况下局域网会直连。客户端在家时直接填网关的局域网 IP，不经 Tailscale |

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
