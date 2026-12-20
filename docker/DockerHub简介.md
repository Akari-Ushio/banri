# 番之理 Banri

自托管追番下载助手：订阅 Mikan 等 RSS，按 Bangumi（bgm.tv）条目认番、对齐集数，推给 qBittorrent 下载，再自动改名整理进 Jellyfin 等媒体库——改名入库不破坏做种。

源码：<https://github.com/Akari-Ushio/banri> · 同系列全部工具：<https://akari-ushio.github.io/ai-dagong/>

```sh
docker run -d --name banri --restart unless-stopped \
  -p 7893:7893 \
  -v /path/to/banri-data:/data \
  akariushio/banri:latest
```

然后打开 `http://<主机>:7893/`，在网页上填 qBittorrent 地址、订阅和媒体库路径。qBittorrent 地址留空时为模拟推送：只算改名方案，不碰 qB。

## docker-compose

```yaml
services:
  banri:
    image: akariushio/banri:latest
    container_name: banri
    restart: unless-stopped
    ports:
      - "7893:7893"
    volumes:
      - /path/to/banri-data:/data
```

改名入库需要容器能访问媒体库：再挂一个媒体库目录（如 `-v /mnt/media/Anime:/media/Anime`）。qBittorrent 看到的路径和容器里不同时，在设置页的「qB 里的媒体库路径」填 qB 那边的路径。

## 说明

- 数据卷 `/data`（配置与数据库），端口 `7893`，时区 Asia/Tokyo。
- 提供 `linux/amd64` 与 `linux/arm64`（同一个 tag 自动匹配架构）。镜像基于 alpine，只含一个静态编译的程序，约 8MB。
- tag：`latest` 跟随最新正式版；`v1.11.0` / `1.11.0` 锁定版本。
- 自带健康检查；可配合 watchtower 等工具自动更新。
- 许可证见源码仓库的 LICENSE。
