# Tether for PS5

Tether 是一套 PS5 Remote Play 串流方案，面向不稳定网络：延迟不累积、断线不掉会话、支持补帧。

目前处于 M0 预研、M1 网关开发阶段，是开发预览，见下面"快速开始"。需求见 [docs/requirements.md](docs/requirements.md)，预研进展见 [docs/m0.md](docs/m0.md)，网关部署见 [docs/gateway.md](docs/gateway.md)。

## 快速开始

目前是开发预览：在 Linux（Wayland）上能局域网直连 PS5 或经家庭网关串流，但还没在真 PS5 + 外网上完整验收过。

### 1. 准备

- **PS5**：在"设定 → 系统 → 远程游玩"里打开"启用远程游玩"。想从待机唤醒的话，在"设定 → 系统 → 省电 → 在待机模式中可使用的功能"里打开"保持连接到互联网"和"允许通过网络开启 PS5"。
- **电脑**：Linux 桌面，Wayland 会话（X11 下能连上但不显示画面）；显卡驱动支持 Vulkan 1.2；最好插网线或用 5 GHz Wi-Fi。
- **账号**：PS5 上登录的那个 PSN 账号（配对时要用它的账号 ID）。

### 2. 安装

**用发布包**：在 [Releases](https://github.com/orionlize/tether-ps5/releases) 下载对应架构（x86_64 或 aarch64）的包。打版本 tag 后由 CI 生成（`.github/workflows/release.yml`），目前还没发过版。

| 系统 | 客户端 | 命令 |
|---|---|---|
| Arch Linux / Arch Linux ARM | `tether-ps5-*.pkg.tar.*` | `sudo pacman -U tether-ps5-*.pkg.tar.*` |
| Debian 13 / Ubuntu 25.04+ | `tether-ps5_*.deb` | `sudo apt install ./tether-ps5_*.deb` |
| Fedora | `tether-ps5-*.rpm` | 先启用 RPM Fusion（FFmpeg 要带 HEVC 解码器），再 `sudo dnf install ./tether-ps5-*.rpm` |

装好后从应用菜单打开 Tether for PS5，或在终端运行 `tether`。网关的包见 [docs/gateway.md](docs/gateway.md)。

**从源码构建**。先装依赖，Arch Linux：

```sh
sudo pacman -S --needed rustup clang pkgconf openssl opus ffmpeg sdl3 \
    shaderc vulkan-icd-loader noto-fonts-cjk iw
rustup default stable    # 客户端要 Rust 1.98+
```

其他发行版装同样的东西：Rust 1.98+、C 编译器和 libclang、pkg-config，OpenSSL、Opus、FFmpeg（libavcodec，带 HEVC 解码器）、SDL3 的开发包，`glslc` 或 `glslangValidator`，Vulkan 加载器和显卡的 Vulkan 驱动，Noto Sans CJK 字体。`iw` 可选，用来检查 Wi-Fi 省电和频段。

然后构建并启动：

```sh
git clone https://github.com/orionlize/tether-ps5.git
cd tether-ps5
git submodule update --init third_party/chiaki-ng
git -C third_party/chiaki-ng submodule update --init \
    third-party/nanopb third-party/jerasure third-party/gf-complete
cd client
cargo run --release
```

第一次构建要编译 GPUI，几分钟到十几分钟。在 Arch 上也可以自己打包：`packaging/arch/PKGBUILD` 的注释里有步骤。

### 3. 在家里直连 PS5

1. 打开客户端，主机页会列出局域网里找到的 PS5。
2. 点"配对"：用"PSN 登录获取"在浏览器里登录，把登录后跳到的网址粘回来，自动填上账号 ID（也可以手填）。再到 PS5 的"设定 → 系统 → 远程游玩 → 关联设备"拿 8 位 PIN 填进去。
3. 配对成功后点"连接"：待机的 PS5 会先被唤醒。PS5 用户设了登录密码的话，连接页会让你输 4 位密码，可以记住。
4. 第一帧出来后进入全屏串流。手柄（USB 或蓝牙）自动接上；没有手柄时键盘代替（方向键、Enter = ×、Backspace = ○，完整键位见下面"客户端页面"一节）。
5. 按 Esc 打开串流菜单，看延迟、码率、丢帧，或者断开。

### 4. 在外面玩：家庭网关 + Tailscale

1. 在家里找一台常开的 Linux 设备（树莓派、NAS、迷你主机都行），最好和 PS5 一起插网线，按 [docs/gateway.md](docs/gateway.md) 装 `ps-gateway` 和 Tailscale。
2. 电脑也装 Tailscale，登录同一个 tailnet。
3. 客户端主机页点"连接网关"，在 Tailscale 设备列表里点网关的"连接"（在家时也可以直接填网关的局域网 IP）。以后启动会自动连。
4. 本机配对过的 PS5 会自动同步到网关，不用再输 PIN。之后照常点"连接"。断开后网关会把会话保留一段时间（默认 10 分钟），回来不用重新登录。
5. 主机页提示走的是 DERP 中继时延迟会比较高，可以按页面上的"部署指南"在国内云服务器上搭 Peer Relay。

### 5. 出了问题

- 诊断页做本机环境检查（网卡、Tailscale、Wi-Fi 省电、Vulkan、实时调度、手柄），不达标的会给出修复办法。
- 每局结束会生成会话报告：每分钟延迟、每次卡顿和断线的时间和原因。在诊断页"最近一局"和"历史记录"里看。
- "导出诊断包"把版本、系统信息和检查结果存到下载目录，可以附到 Issue 里（不含 IP 和设备名）。
- 本地文件：配对在 `~/.config/ps-streaming/hosts/`（含密钥，别外传），设置在 `~/.config/ps-streaming/settings.json`，会话报告在 `~/.local/state/ps-streaming/reports/`。

## 结构

| 路径 | 内容 |
|---|---|
| `third_party/chiaki-ng` | chiaki-ng 子模块（PS5 协议库的 C 实现） |
| `crates/chiaki-sys` | 从子模块编译 chiaki-ng 协议库，并生成 FFI 绑定 |
| `crates/chiaki` | 安全的 Rust 封装 |
| `crates/consoles` | 本机知道的主机：配对记录的读写、局域网发现、唤醒；probe 和客户端共用 |
| `crates/psn` | PSN 登录：在浏览器里登录，换回注册要用的账号 ID |
| `crates/gwproto` | 网关和客户端之间的协议：控制消息、媒体包格式、FEC、帧重组与补发、带宽估计，以及客户端一侧的连接（`link`） |
| `gateway` | 网关程序 `ps-gateway`：配对、发现、唤醒 PS5，建会话，把码流转成自己的协议发给客户端 |
| `deploy` | 网关的 Dockerfile、compose 文件、systemd 单元和配置文件样例 |
| `crates/interp` | T1 补帧：Vulkan 计算着色器上的运动估计与合成，内插（倍帧）和外插（丢帧补偿） |
| `tools/probe` | M0 用的命令行探测工具 |
| `tools/t1bench` | T1 的画质、耗时、功耗评测 |
| `tools/gpui-proto` | 界面原型：GPUI 窗口叠在自管的 Vulkan 视频子表面上（独立 workspace，不参与主构建） |
| `client` | Linux 客户端：应用页面（主机、配对、设置、诊断、关于）用 GPUI + gpui-component，串流画面在自管的 Vulkan 子表面上；连上网关时经网关配对、唤醒、串流，没有网关时在局域网里直连 PS5（独立 workspace） |
| `packaging` | 发布包：源码包脚本、Arch 的 PKGBUILD、桌面文件和图标；deb / rpm 的配置在 `client` 和 `gateway` 的 Cargo.toml 里 |
| `.github/workflows` | CI（每次推送和 PR：构建、测试）和发版（推 `v*` tag：打 Arch、deb、rpm 包并发 Release） |

## 构建

需要 Rust 1.93+（更早的版本没试过）、C 编译器、libclang、pkg-config，以及 OpenSSL（libcrypto）和 libopus 的开发包。补帧部分还要着色器编译器 `glslc`（shaderc）或 `glslangValidator`（glslang），运行时要 Vulkan 加载器和支持 Vulkan 1.2 的驱动；没有可用的 Vulkan 设备时，补帧测试打印提示后跳过。

```sh
git submodule update --init third_party/chiaki-ng
git -C third_party/chiaki-ng submodule update --init \
    third-party/nanopb third-party/jerasure third-party/gf-complete
cargo build
cargo test
```

## 用法

```sh
# 在局域网里找主机（默认对每个网卡的广播地址都发一遍）
cargo run -p probe -- discover
# 直接问某个地址
cargo run -p probe -- discover --host 192.168.1.23

# 用 PSN 登录查账号 ID：打开它给的网址登录，再把页面跳到的网址粘回来
cargo run -p probe -- psn-login
# 注册。PIN 在 PS5 的“设定 → 系统 → 远程游玩 → 关联设备”里
cargo run -p probe -- regist --host 192.168.1.23 --account-id <PSN 账号 ID> --pin 12345678
# 列出已注册的主机
cargo run -p probe -- hosts
# 从待机唤醒，等它就绪
cargo run -p probe -- wakeup
# 串流 10 秒：存下 HEVC 裸流和每帧到达时间，连上后按一下 ○
cargo run -p probe -- stream --wake --seconds 10 --out ps5.h265 --timing ps5.csv --tap circle
ffplay ps5.h265
```

- PSN 账号 ID 可以用 chiaki-ng 的"PSN Login"或"Public Lookup"查到（base64 格式），也可以直接给数字 user ID。
- 注册得到的密钥存在 `~/.config/ps-streaming/hosts/<MAC>.conf`，权限 600，客户端用的也是这份。拿到这个文件的人可以用你的账号远程连你的 PS5，不要提交到仓库，也不要发给别人。
- 只注册了一台主机时，`wakeup` 和 `stream` 不用带参数；注册了多台时，用 `--id <MAC>` 或 `--host` 指定。

日志级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug`。

### 网关

部署、配对、Tailscale 和 Peer Relay 见 [docs/gateway.md](docs/gateway.md)。浏览器打开 `http://<网关地址>:9420/` 是网关的只读运维网页：运行状况、PS5、会话曲线、健康检查和最近事件。不接 PS5 也能试：网关带 `--fake-console` 时多一台 FAKE-PS5，发假帧（画面是噪声）。

```sh
cargo run --release -p ps-gateway -- run --fake-console
# 另开一个终端：经网关串流 10 秒，报告丢包、FEC、补发、带宽和帧间隔
cargo run --release -p probe -- gw-stream --mac 020000000001
# 在客户端收包处模拟 5% 丢包、20ms 延迟加 0–10ms 抖动
cargo run --release -p probe -- gw-stream --mac 020000000001 --loss 5 --delay-ms 20 --jitter-ms 10
# 真 PS5：网关先配对（见 docs/gateway.md），再
cargo run --release -p probe -- gw-stream --wake --seconds 20
```

- 其他选项：`--keep`（退出时保留会话，再连就接着用）、`--takeover`（接管别的设备）、`--device <名字>`（假装成另一台设备）、`--rebind-after <秒>`（中途换本地端口，模拟换网）、`--accept-downgrade`（接受降档建议）、`--out`、`--timing`、`--tap`，见 `--help`。

### 补帧评测

```sh
# 倍帧：抽掉奇数帧再补回来，和原片比 PSNR / SSIM，并给出各阶段的 GPU 耗时
ffmpeg -i clip.mp4 -frames:v 300 -f yuv4mpegpipe -pix_fmt yuv420p - \
    | cargo run --release -p t1bench -- eval - --csv t1.csv
# 丢帧补偿：用前两帧预测下一帧（--ahead 2 预测再下一帧）
ffmpeg -i clip.mp4 -frames:v 300 -f yuv4mpegpipe -pix_fmt yuv420p - \
    | cargo run --release -p t1bench -- eval - --mode extrap
# 生成测试片段（镜头平移，叠静止 HUD），HUD 区域单独打分
scripts/gen-t1-clips.sh clip.mp4 clips
ffmpeg -i clips/pan_hud.mkv -f yuv4mpegpipe -pix_fmt yuv420p - \
    | cargo run --release -p t1bench -- eval - --roi 40:40:440:130
# 给别的插帧结果打分（例如 FFmpeg minterpolate 的输出），只比奇数帧
cargo run --release -p t1bench -- score ref.y4m test.y4m --frames odd
# 功耗（用电池时测）：30→60 倍帧，工作 6 秒、空闲 6 秒交替 40 次
cargo run --release -p t1bench -- power --input clip.y4m --frames 120 \
    --work interp --rate 30 --seconds 6 --idle 6 --cycles 40
```

- `PS_VK_DEVICE=<名字的一部分>` 选 GPU；`PS_VK_VALIDATION=1` 打开 Vulkan 验证层并统计报错（要装 `vulkan-validation-layers`）。
- Asahi Linux 上要装 Honeykrisp（`vulkan-asahi` 包），没装时可以用 `VK_DRIVER_FILES` 指向解压出来的驱动，见 [docs/m0.md](docs/m0.md) 第 8 项。
- 测试结果和方法见 docs/m0.md 第 8 项。

### 界面原型（GPUI）

`tools/gpui-proto` 用 crates.io 上的 GPUI 快照（`gpui-pre`），第一次编译要拉约 500 个 crate。

```sh
# 全屏跑 11 秒：视频加浮层、浮层动画、主机列表页三个阶段，最后打印每个阶段视频的上屏统计
tools/gpui-proto/run.sh out
# 视频叠在 GPUI 上面（浮层被盖住），看合成器能不能直通扫描输出
PROTO_VIDEO_ABOVE=1 tools/gpui-proto/run.sh out-above
```

- 只支持 Wayland。屏幕关着（合盖、息屏）时合成器不出帧，统计没有意义。
- 在 niri 上每个阶段截一张图（只在原型是当前全屏窗口时截），不碰剪贴板。
- 结论见 docs/m0.md 附录"界面用 GPUI"。

### 客户端页面（GPUI）

```sh
cd client
cargo run                              # 主机页
cargo run -- --page diagnostics        # 从某一页开始；--help 列出全部
cargo run -- --connect                 # 启动后直接连第一台已配对的 PS5
cargo test                             # 含无头界面测试：在 gpui 的测试平台上用假后端点过主要流程
cargo test -- --ignored live_stream    # 真机：连本机配对的 PS5 收 8 秒流（会放出声音）
# 经网关：另开终端 ps-gateway run --fake-console --port 19420 --data /tmp/gw，再
PS_GATEWAY=127.0.0.1:19420 cargo test -- --ignored through_the_gateway
```

- 客户端额外需要 FFmpeg（libavcodec，要带 HEVC 解码器）、SDL3、libopus 的开发包，以及 `glslc` 或 `glslangValidator`。

- 用的是真实数据：没连网关时，主机来自本机的配对记录（和 probe 共用）加局域网发现，配对页直接向 PS5 注册；连上网关后，主机列表、配对、唤醒、删除配对都经网关（见下面"网关"）。账号 ID 可以用 PSN 登录获取（在默认浏览器里登录，再把页面跳到的网址粘回配对页）；诊断页的环境检查在本机现查。
- 主机卡片上的删除按钮删掉本机（或网关上）保存的配对（会先确认）。PS5 的"关联设备"里还会列着这台电脑或网关，要在 PS5 上删。
- 网关（`ps-gateway`，部署见 docs/gateway.md）：
  - 主机页的"连接网关"打开网关页：列出 `tailscale status` 里的设备，在线的每台都有"连接"按钮（问它 9420 端口上有没有网关）；也可以手动填 MagicDNS 名称、Tailscale IP，或在家时填网关的局域网 IP。连上后记在 `~/.config/ps-streaming/gateway`，下次启动自动连；连不上时主机页说明原因、可以重试，期间先列本机在局域网里找到的 PS5。网关页的"不用网关"回到局域网直连。
  - 连上后主机列表来自网关（它配对过的、它在家里局域网看到的），每 5 秒刷新一次：别的设备正在串流的主机显示"使用中"和"接管"，网关保留着的会话显示倒计时、"继续串流"和"结束会话"。
  - 这台电脑配对过、网关还没配对的 PS5，连上网关后自动把本机的配对（连同记住的登录密码）交给网关保存，网关就能直接用，不用在 PS5 上再输一次 PIN。网关看不到的 PS5（关机、不在网关的局域网里）也会同步，列在最后显示"离线"。没同步成的显示"这台电脑配对过，网关还没有"和"同步到网关"按钮，点一下再试。网关已有自己的配对时不会覆盖；想换成本机这份，先在主机卡片上删掉网关的配对，再点"同步到网关"。在这里删掉网关的配对后不会再自动送回去（记在 `~/.config/ps-streaming/gateway-sync-skipped`）。命令行是 `ps-gateway import`（见 docs/gateway.md）。
  - 经网关串流：网关先测带宽再选档位（设置里分辨率和码率都不是"自动"时照设置，不测）；画面、声音、手柄、补帧和直连一样。断开（菜单里的"断开"或 Q）后网关按设置里"断开后保持会话"的分钟数保留会话，回来时不用重新登录 PS5；连接中途取消则让网关结束会话。
  - 断线：1 秒收不到网关的包算中断，画面停住、3 秒后出重连面板；"立即重试"换一个新的本地端口重连（网关跟着新地址走）；网关回来后画面继续，超过保留时间则显示"会话已过期"，"重新连接"从头建会话。
  - 被另一台设备接管时串流结束，提示是谁接管的，可以"接管回来"；连接时主机正被别的设备用，则弹出接管确认。
  - 网关建议降档时（这条路带不动当前码率）：设置里"弱网时"是"先问我"就在左上角提示，串流菜单里点"降档"；是"自动降档"就直接降并提示。
  - PS5 的登录密码：网关有存的就自动用；没有或不对时在连接页输入，勾选"记住"时存到网关上（`ps-gateway login-pin` 也能设）。
  - 设备 ID 在 `~/.config/ps-streaming/device-id`（随机生成），网关按它区分设备，同一台电脑重连不算接管。
- 设置改了就存到 `~/.config/ps-streaming/settings.json`，下次启动照旧；文件坏了或缺项时那几项用默认值。
- 每局串流结束（不到 5 秒的除外）生成会话报告：每分钟的估算延迟、每次卡顿和断线的时间、时长和原因（丢包、带宽不足、解码超时、网络抖动、网络中断）。报告存在 `~/.local/state/ps-streaming/reports/<日期>-<开始时间>.json`（跟 `XDG_STATE_HOME` 走），只留最近 30 局，重启后还在。诊断页"最近一局"打开最新的一份；有两局以上时旁边有"历史记录"，列出保留的每一局（时间、主机、时长、结论、平均延迟、卡顿和断线次数），点一行看那一局的报告（`client --page reports` 直接打开）。
- 没连网关时，"连接"是局域网直连串流：待机时先唤醒，再登录 PS5，等第一帧画面上屏后进入串流（默认全屏）。1080p、HEVC，帧率跟设置里的 30 / 60 走。
  - 画面：FFmpeg 单线程软解，Vulkan 画在 GPUI 窗口上层的 Wayland 子表面上，打开串流菜单时退到下层（只支持 Wayland，X11 下能连上但不显示画面）。
  - 声音和手柄走 SDL3：第一个手柄自动接上，支持震动。没有手柄时键盘代替：方向键是十字键，Enter 是 ×，Backspace 是 ○，Q / E 是 □ / △，WASD 和 IJKL 是左右摇杆，Z / C 是 L1 / R1，1 / 3 是 L2 / R2，O 是 OPTIONS，P 是 PS 键，T 是触摸板。
  - 画面左上角显示帧率和延迟，每 0.5 秒更新。帧率是实际上屏的帧数；延迟是网络往返时间：直连时本机 ping PS5（chiaki-ng 不提供实时往返时间），PS5 不回 ping 时显示"--"；经网关时是到网关的往返。
  - 串流中按 Esc（或 Ctrl+Alt+M）打开串流菜单，里面有分辨率、帧率、延迟、码率、解码耗时、丢帧、手柄状态和"断开"按钮；菜单里按 Q 断开、按 Esc 回到游戏。进画面后的头 10 秒，左上角会提示"按 Esc 打开菜单"。设置里的"统计浮层"选"关闭"时左上角不显示数字，选"详细"时多显示码率、解码耗时和丢帧。
  - 补帧（T1，`crates/interp`，在单独的 Vulkan 设备上算，帧经内存进出）：
    - "丢帧补偿"：某帧到点没到（迟到或丢了），就用前两帧预测它，最多连着预测 2 帧，之后停住等下一帧；迟到的帧随后到了就换上真帧。不加延迟。
    - "倍帧"：每两帧之间插一帧，画面整体晚半帧。要屏幕刷新率至少是串流帧率的 2 倍，否则按"丢帧补偿"走。
    - "自动"和"倍帧"现在效果一样。屏幕刷新率还没读，按 60 Hz 算，所以 60 帧串流只有丢帧补偿，30 帧串流才倍帧。
    - 跟着主机卡片上的补帧设置走（没单独设时用设置页的）。串流菜单里显示实际用的模式；"统计浮层"选"详细"时，左上角和菜单显示补帧占比（上屏的帧里有多少是算出来的）。日志里有每次串流补了多少帧。
    - Vulkan 起不来或补帧出错时自动关掉补帧，串流照常。
  - PS5 的用户设了登录密码时，"登录 PS5"这步停下来，在连接页输入 4 位密码远程解锁（输满 4 位自动提交，PS5 等多久都不算超时）。默认勾选"在这台电脑上记住"：PS5 接受后存进本机配对记录（`login_pin`），下次自动填；PS5 说密码不对时忘掉它并重新询问。重新配对会清掉记住的密码。`probe stream` 没给 `--login-pin` 时也用它。
  - 还没有：识别 60 帧串流里的 30 帧游戏（FR-FI-04）、按温度和电量降档、直连时的断线检测（经网关时有）、egui 浮层。
- 查 Wi-Fi 省电模式要装 `iw`。
- "导出诊断包"写到下载目录（`diag-*.txt`），目前只含版本、系统信息、检查结果和设置，不含 IP、设备名和主机名。
- 字体用 Noto Sans CJK SC 和 Noto Sans Mono。

## 许可证

AGPL-3.0-only，见 [LICENSE](LICENSE)。`third_party/chiaki-ng` 沿用其自身许可证（AGPL-3.0-only，附 OpenSSL 例外）。

本项目与 Sony Interactive Entertainment 无关。PlayStation 和 PS5 是其商标。
