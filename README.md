# 番之理 Banri

自托管的追番下载助手。订阅 RSS，按 Bangumi（bgm.tv）条目认番、对集数，推给 qBittorrent 下载，再改名整理进 Jellyfin 等媒体库；改名入库不影响 qBittorrent 做种。

## 截图

> 以下截图为真实使用数据：取自作者 12-03 的实际追番数据备份，在本机离线实例（v1.11.0）上截取；RSS 订阅源已清空、qBittorrent 未配置（模拟推送），字幕组信息已打码，其余保持原样。

**追番首页**：正在追的季、集数进度和最近动作一屏看完。

![追番首页](docs/images/home.png)

**剧集表**：每一集按 bgm.tv 编号逐集对上，特别篇 6.5 单列；未播出的集数也列在表里。

![剧集表](docs/images/season.png)

**问题**：认不出集数的条目挂起在这里，等你确认或忽略，不会乱下乱改名（截图为空状态：这份数据里没有挂起条目）。

![问题列表](docs/images/problems.png)

**设置**：RSS 订阅源、过滤和通知都在网页里配置（截图中订阅源已清空）。

![设置](docs/images/settings.png)

## 设计取舍

- **以 Bangumi 条目为准**：每一季对应 bgm.tv 上的一个条目，季度归属看条目，不靠标题推断；字幕组换了标题写法，也还是同一个条目。
- **集数跟 bgm.tv 一致**：连续编号和每季重编都换算成 bgm.tv 上的编号；.5 集、第 0 集按 Bangumi 的实际归类处理。
- **过滤用勾选**：分辨率、合集、先行版等条件在网页上勾选，不用写正则；`v2` 这类修正版照常接收。
- **出问题主动告知**：自带健康检查和通知。
- **核心优先**：订阅、识别、集数、入库、保种这条主链路先做扎实，功能保持克制。

## 订阅来源

- Mikan「我的番组」聚合 RSS
- 其他站点的 RSS：在设置里给 RSS 指定对应的 bgm.tv 条目链接；描述里自带 bgm.tv 链接的会自动识别

## 编译

需要 Rust（stable）。

```sh
cargo build --release
cargo test --locked
```

## 运行

```sh
banri serve --data /path/to/data --listen 0.0.0.0:7893 --interval 15
```

数据目录也可以用环境变量 `BANRI_DATA` 指定。打开 `http://<主机>:7893/` 在网页上配置 qBittorrent 地址、订阅和媒体库路径。qBittorrent 地址留空时为模拟推送：只算改名方案，不碰 qB。

### 下载

每个正式版在 GitHub Releases 页提供 x86_64 与 aarch64（arm64）两种静态编译程序包（附 sha256 校验），解压即可运行，不依赖系统库。

### Docker

现成镜像在 Docker Hub（`akariushio/banri`，linux/amd64 与 linux/arm64）：

```sh
docker run -d --name banri --restart unless-stopped \
  -p 7893:7893 \
  -v /path/to/banri-data:/data \
  -v /mnt/media/Anime:/media/Anime \
  akariushio/banri:latest
```

第二个 `-v` 挂媒体库；qBittorrent 看到的路径和容器里不同时，在设置页填「qB 里的媒体库路径」。`latest` 跟随最新正式版，`v1.11.0` 这类 tag 锁定版本。docker-compose 写法见 [docker/DockerHub简介.md](docker/DockerHub简介.md)。

镜像默认时区为 Asia/Tokyo，数据卷 `/data`，端口 7893。

正式版的程序包和镜像由 GitHub Actions 在推送版本标签时自动编译发布，流程见 [docker/发布镜像.md](docker/发布镜像.md)。自己在本地打测试镜像：`docker/Dockerfile` 只打包静态编译的程序，`docker/build.sh` 在本机用 musl 目标编译后，通过 ssh 传到 Docker 主机上打镜像：

```sh
docker/build.sh user@docker-host
```

也可以把默认目标写进 `docker/build.local`（不进版本库）：

```sh
BANRI_HOST=root@docker-host
SSH_KEY=$HOME/.ssh/id_ed25519
```

## 支持

番之理免费开源，所有功能对所有人一致。如果你用得顺手，想帮我们分摊一点服务器和算力开销，可以在爱发电随手投喂：<https://afdian.com/a/desklightlab>。纯自愿，不附带任何专属功能或额外回报。

<a href="https://afdian.com/a/desklightlab"><img src="docs/images/afdian-poster.png" alt="爱发电主页海报" width="300"></a>

## 许可

MIT，见 [LICENSE](LICENSE)。依赖的第三方 crate 各自的许可见其源码包。

本工具只负责整理你自己订阅的 RSS 与下载任务，不提供、不托管任何内容；请遵守所在地法律和各站点的使用规约。

---

同系列：AI打工挣算力 · 全部工具见 <https://akari-ushio.github.io/ai-dagong/> · 演示视频见 B 站「AI打工挣算力」
