# 番之理 Banri

自托管的追番下载助手。订阅 RSS，按 Bangumi（bgm.tv）条目认番、对集数，推给 qBittorrent 下载，再改名整理进 Jellyfin 等媒体库；改名入库不影响 qBittorrent 做种。

## 截图

**追番首页**：正在追的季、集数进度和最近动作一屏看完。

![追番首页](docs/images/home.png)

**剧集表**：每一集按 bgm.tv 编号逐集对上，特别篇与未播出集数一目了然。

![剧集表](docs/images/season.png)

## 特点

- **以 Bangumi 条目为准**：每一季对应 bgm.tv 上的一个条目，季度归属看条目而非猜标题；字幕组换了命名写法，也还是同一个条目。
- **集数跟 bgm.tv 一致**：连续编号和每季重编都换算成 bgm.tv 上的编号；`.5` 集、第 0 集按 Bangumi 的实际归类处理。
- **自动跳过合集**：标题没写集数时，番之理会检查可下载的种子文件；多个正片文件能明确认出是不同集才跳过；同集多版本或分不清时会挂起。只有一个正片文件则尝试从文件名认集数。最低分辨率和是否跳过先行版可在网页上设置；`v2` 这类修正版照常接收。
- **支持多类订阅源**：支持 Mikan「我的番组」聚合 RSS，也支持其他站点 RSS（可在设置中绑定 bgm.tv 条目，或自动识别描述中的 bgm.tv 链接）。
- **异常主动提醒**：认不出集数的条目会挂起等待确认，不会乱下乱改名；自带健康检查与通知。

## 快速开始

### Docker（推荐）

提供 `linux/amd64` 与 `linux/arm64` 多架构镜像（`akariushio/banri`），数据卷 `/data`，端口 `7893`：

```sh
docker run -d --name banri --restart unless-stopped \
  -p 7893:7893 \
  -e TZ=Asia/Shanghai \
  -v /path/to/banri-data:/data \
  -v /mnt/media/Anime:/media/Anime \
  akariushio/banri:latest
```

或使用 `docker-compose.yml`：

```yaml
services:
  banri:
    image: akariushio/banri:latest
    container_name: banri
    restart: unless-stopped
    ports:
      - "7893:7893"
    environment:
      - TZ=Asia/Shanghai
    volumes:
      - /path/to/banri-data:/data
      - /mnt/media/Anime:/media/Anime
```

打开 `http://<主机>:7893/` 在网页上配置 qBittorrent、订阅源和媒体库路径。qBittorrent 地址留空时为模拟推送（只算改名方案，不碰 qB）；若 qBittorrent 看到的路径与容器内不同，在设置页填写「qB 里的媒体库路径」。`latest` 跟随最新正式版，也可用 `v1.12.0` 这类 tag 锁定版本。

> 时区说明：上方示例默认设为东八区（`TZ=Asia/Shanghai`，北京时间）。不设 `TZ` 时默认按日本时间显示；如需其他时区，填对应的 IANA 时区名（如 `Asia/Tokyo`、`Europe/London`）。

### 二进制下载

每个正式版在 [GitHub Releases](https://github.com/Akari-Ushio/banri/releases) 提供 `x86_64` 与 `aarch64` 静态编译包（附 sha256 校验），解压即可运行：

```sh
banri serve --data /path/to/data --listen 0.0.0.0:7893 --interval 15
```

数据目录也可以用环境变量 `BANRI_DATA` 指定。

### 从源码编译

需要 Rust（stable）：

```sh
cargo build --release
cargo test --locked
```

> 镜像自动发布与本地打包说明见 [docker/发布镜像.md](docker/发布镜像.md)。

## 支持

番之理免费开源，所有功能对所有人一致。如果你用得顺手，想帮我们分摊一点服务器和算力开销，可以在爱发电随手投喂：<https://afdian.com/a/desklightlab>。纯自愿，不附带任何专属功能或额外回报。

<a href="https://afdian.com/a/desklightlab"><img src="docs/images/afdian-poster.png" alt="爱发电主页海报" width="300"></a>

## 许可

MIT，见 [LICENSE](LICENSE)。

本工具只负责整理你自己订阅的 RSS 与下载任务，不提供、不托管任何内容；请遵守所在地法律和各站点的使用规约。

---

同系列：AI打工挣算力 · 全部工具见 <https://akari-ushio.github.io/ai-dagong/> · 演示视频见 B 站「AI打工挣算力」
